# /// script
# requires-python = ">=3.11"
# dependencies = ["altair>=5.4", "polars", "vl-convert-python"]
# ///
"""Keep a history of `vogls-test bench` runs and plot it.

    uv run history.py add bench.ndjson --name my-change --description "What changed"
    uv run history.py add bench.ndjson --commit HEAD
    uv run history.py plot -n 10

`add` appends one bench run as a single line to the database (default: `database.ndjson`
next to this script):

    {"name": ..., "description": ..., "timestamp": "<ISO 8601>", "tests": [<bench lines>]}

With `--commit REV` the name is the commit's short hash, the description its subject line and
the timestamp its committer date; the full hash is stored as "commit".

`plot` takes the last N runs by timestamp and writes one interactive HTML page (Altair /
Vega-Lite; hover a point for the run's name, description, time and value):

    1. the geometric mean of run time, compile time, VIR instructions and events, one line per
       configuration;
    2. the same four metrics for a single test, picked from a dropdown.

It also writes static SVGs (default: `plots/` next to this script): `geomean-<metric>.svg` and
`tests/<test>.svg`. Hovering a point there shows its run, description, time and value through
a native SVG <title>, so it works in any browser without scripts.

A geometric mean is only taken over the tests that have a result for that configuration
in *every* plotted run, so adding or removing a test does not move the line.
"""

import argparse
import json
import re
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path

import polars as pl

from schema import benchSchema

HERE = Path(__file__).resolve().parent

# Categorical slots in fixed order (validated palette, light mode). A configuration keeps its
# slot for the whole page, so its colour never depends on which other lines are present.
SERIES = ["#257de0", "#f47230", "#00b894", "#f2a600", "#ee7fac", "#008a17", "#6a4ce2", "#ec4647"]
SURFACE = "#ffffff"
TEXT = "#191919"
TEXT_2 = "#666666"
GRID = "#e6e6e6"

METRICS = [
    # key, title, unit, repeated measurement?
    ("run_time", "Run time", "s", True),
    ("compile_time", "Compile time", "s", True),
    ("vir_instructions", "VIR instructions", "", False),
    ("events", "Events", "", False),
]


# --------------------------------------------------------------------------------------------
# Database
# --------------------------------------------------------------------------------------------


# One line per bench run: its metadata plus the whole `vogls-test bench` output.
DB_SCHEMA = pl.Schema({
    "name": pl.String(),
    "description": pl.String(),
    "timestamp": pl.String(),  # ISO 8601 with UTC offset, as written by `add`
    "commit": pl.String(),     # full hash, only for entries added with --commit
    "tests": pl.List(pl.Struct(benchSchema)),
})


def read_bench(path: Path) -> pl.DataFrame:
    try:
        df = pl.read_ndjson(path, schema=benchSchema)
    except (OSError, pl.exceptions.PolarsError) as e:
        sys.exit(f"{path}: {e}")
    if df.is_empty():
        sys.exit(f"{path}: no bench results")
    if df["name"].null_count() or df["configs"].null_count():
        sys.exit(f"{path}: not `vogls-test bench` output (lines without name or configs)")
    return df


def read_db(path: Path) -> pl.DataFrame:
    if not path.exists() or path.stat().st_size == 0:
        return pl.DataFrame(schema=DB_SCHEMA)
    try:
        return pl.read_ndjson(path, schema=DB_SCHEMA)
    except pl.exceptions.PolarsError as e:
        sys.exit(f"{path}: {e}")


def parse_timestamp(s: str) -> datetime:
    ts = datetime.fromisoformat(s)
    # Naive timestamps are taken as local time so they still sort against aware ones.
    return ts if ts.tzinfo else ts.astimezone()


def cmd_add(args: argparse.Namespace) -> None:
    tests = read_bench(args.bench).to_dicts()

    if args.commit:
        if args.description is not None or args.timestamp is not None:
            sys.exit("--commit takes the description and timestamp from git; "
                     "don't combine it with --description or --timestamp")
        commit, name, description, ts = git_commit(args.commit)
    else:
        commit, name, description = None, args.name, args.description or ""
        ts = parse_timestamp(args.timestamp) if args.timestamp else datetime.now(timezone.utc)

    db = args.db
    if name in read_db(db)["name"]:
        sys.exit(f"{db}: an entry named {name!r} already exists")

    entry = {
        "name": name,
        "description": description,
        "timestamp": ts.isoformat(),
        **({"commit": commit} if commit else {}),
        "tests": tests,
    }
    with db.open("a") as f:
        f.write(json.dumps(entry, separators=(",", ":")) + "\n")
    print(f"added {name!r} ({len(tests)} tests, {ts.isoformat()}) to {db}")
    if description:
        print(f"  {description}")


def git_commit(rev: str) -> tuple[str, str, str, datetime]:
    """(full hash, short hash, subject line, committer date) of `rev` in this repository."""
    try:
        out = subprocess.run(
            ["git", "-C", str(HERE), "show", "-s", "--format=%H%n%h%n%cI%n%s", f"{rev}^{{commit}}", "--"],
            check=True, capture_output=True, text=True,
        ).stdout
    except FileNotFoundError:
        sys.exit("git not found")
    except subprocess.CalledProcessError as e:
        sys.exit(f"git: {e.stderr.strip() or f'cannot resolve {rev!r}'}")
    full, short, date, subject = out.rstrip("\n").split("\n", 3)
    return full, short, subject, parse_timestamp(date)


# --------------------------------------------------------------------------------------------
# Data shaping
# --------------------------------------------------------------------------------------------


def load_long(runs: pl.DataFrame) -> pl.DataFrame:
    """All runs as one long frame: run, order, description, timestamp, test, config, metric,
    value, std. Skipped tests, failed configurations and missing values are dropped; repeated
    measurements become their mean and (population) standard deviation."""
    df = (
        runs.explode("tests")
        .unnest("tests")
        .rename({"name": "test"})
        .filter(pl.col("skipped").is_null())
        .explode("configs")
        .unnest("configs")
        .filter(pl.col("error").is_null())
        .with_columns(config=pl.format("{} · {} · O{}", "backend", "mode", "opt_rounds"))
    )
    keep = ["run", "order", "description", "timestamp", "test", "config"]
    return pl.concat([
        df.select(
            *keep,
            metric=pl.lit(key),
            value=pl.col(key).list.mean() if repeated else pl.col(key).cast(pl.Float64),
            std=pl.col(key).list.std(ddof=0) if repeated else pl.lit(0.0),
        )
        for key, _, _, repeated in METRICS
    ]).drop_nulls(["value"])


def with_labels(df, extra=None):
    """Add `label` (formatted value ± std) and `hover` (the SVG <title> text, one fact per line)."""
    units = {key: unit for key, _, unit, _ in METRICS}
    label = pl.struct("value", "std", "metric").map_elements(
        lambda r: fmt_value(r["value"], units[r["metric"]])
        + (f" ± {fmt_value(r['std'], units[r['metric']])}" if r["std"] else ""),
        return_dtype=pl.String,
    )
    df = df.with_columns(label=label)
    return df.with_columns(hover=pl.concat_str(
        "run",
        pl.when(pl.col("description") != "").then("description"),
        "timestamp",
        pl.format("{}: {}", "config", "label"),
        extra,
        separator="\n", ignore_nulls=True,
    ))


def select_runs(db: pl.DataFrame, n: int) -> pl.DataFrame:
    """The last `n` runs by timestamp, as run, order, description, timestamp (display), tests."""
    return (
        db.sort(pl.col("timestamp").str.to_datetime(time_zone="UTC"))
        .tail(n)
        .with_row_index("order")
        .select(
            "order",
            run="name",
            description=pl.col("description").fill_null(""),
            # The run's own wall-clock time, e.g. "2026-12-14 12:19".
            timestamp=pl.col("timestamp").str.slice(0, 16).str.replace("T", " "),
            tests="tests",
        )
    )


def fmt_value(v: float, unit: str) -> str:
    if unit == "s":
        if v >= 1:
            return f"{v:.4g} s"
        if v >= 1e-3:
            return f"{v * 1e3:.4g} ms"
        return f"{v * 1e6:.4g} µs"
    return f"{v:,.0f}"


# --------------------------------------------------------------------------------------------
# Charts
# --------------------------------------------------------------------------------------------


def line_chart(alt, data, *, title, unit, run_order, configs, band, width, height, name):
    """Lines per configuration over the runs, with a hover rule and a tooltip per point.

    `data` is a polars frame with the columns run, order,
    description, timestamp, config, value, lo, hi, label (+ extra tooltip columns).
    """
    x = alt.X("run:N", sort=run_order, title=None, axis=alt.Axis(labelAngle=-30, labelLimit=160))
    y_title = "seconds" if unit == "s" else "count"
    y = alt.Y("value:Q", title=y_title, scale=alt.Scale(zero=True),
              axis=alt.Axis(format="~s", tickCount=5,
                                  labelExpr="datum.value == 0 ? '0' : datum.label"))
    color = alt.Color("config:N", title="Configuration",
                      scale=alt.Scale(domain=configs, range=SERIES[: len(configs)]),
                      legend=alt.Legend(orient="right"))

    hover = alt.selection_point(name=f"hover_{name}", on="pointerover", nearest=True,
                                fields=["run"], empty=False, clear="pointerout")

    # Only the points carry an ARIA label (`description`); the SVG export turns exactly those
    # labels into <title> hover tooltips, so every other layer has `aria=False`.
    base = alt.Chart(data).encode(x=x, color=color)
    layers = []
    if band:
        layers.append(base.mark_area(opacity=0.12, aria=False).encode(y="lo:Q", y2="hi:Q"))
    layers.append(base.mark_line(strokeWidth=2, strokeJoin="round", strokeCap="round",
                                 aria=False).encode(y=y))
    # Invisible, wide hit targets so the whole column reacts, not just the 8px dot.
    layers.append(base.mark_rule(strokeWidth=24, opacity=0.001, aria=False).encode(
        x=x, color=alt.value("transparent")).add_params(hover))
    layers.append(base.mark_rule(color="#b0b0b0", strokeWidth=1, aria=False).encode(
        x=x, color=alt.value("#b0b0b0")).transform_filter(hover))
    layers.append(base.mark_point(filled=True, size=70, stroke=SURFACE, strokeWidth=2, opacity=1)
                  .encode(
                      y=y,
                      size=alt.condition(hover, alt.value(140), alt.value(70)),
                      description=alt.Description("hover:N"),
                      tooltip=[
                          alt.Tooltip("run:N", title="Run"),
                          alt.Tooltip("description:N", title="Description"),
                          alt.Tooltip("timestamp:N", title="Time"),
                          alt.Tooltip("config:N", title="Configuration"),
                          alt.Tooltip("label:N", title="Value"),
                          *[alt.Tooltip(f"{c}:N", title=t) for c, t in (("tests", "Tests"),)
                            if c in getattr(data, "columns", [])],
                      ],
                  ))
    return alt.layer(*layers).properties(title=title, width=width, height=height)


def style(chart):
    return chart.configure(
        background=SURFACE,
        font="system-ui, -apple-system, Segoe UI, sans-serif",
    ).configure_view(stroke=None).configure_axis(
        gridColor=GRID, domainColor=GRID, tickColor=GRID, labelColor=TEXT_2, titleColor=TEXT_2,
        labelFontSize=11, titleFontSize=11, titleFontWeight="normal",
    ).configure_axisX(grid=False).configure_title(
        color=TEXT, subtitleColor=TEXT_2, anchor="start", fontSize=13, fontWeight=600,
    ).configure_legend(labelColor=TEXT, titleColor=TEXT_2, symbolStrokeWidth=2,
                       # Otherwise the symbols inherit the faint opacity of the ± std band.
                       symbolOpacity=1, symbolType="circle")


# A point mark as Vega writes it to SVG: a self-closing element with its ARIA label.
_POINT = re.compile(r'<(\w+)([^<>]*?\baria-label="([^"]*)"[^<>]*?\baria-roledescription="point"[^<>]*?)/>')


def save_svg(chart, path: Path) -> None:
    """Render to a static SVG in which hovering a point shows its run (a native <title>)."""
    import vl_convert as vlc

    svg = vlc.vegalite_to_svg(chart.to_json())
    # The attribute value is already XML-escaped, so it is valid element text as-is.
    svg = _POINT.sub(lambda m: f"<{m[1]}{m[2]}><title>{m[3]}</title></{m[1]}>", svg)
    path.write_text(svg)


def cmd_plot(args: argparse.Namespace) -> None:
    import altair as alt

    db = read_db(args.db)
    if db.is_empty():
        sys.exit(f"{args.db}: no runs yet; use `add` first")
    runs = select_runs(db, args.n)
    n_runs = runs.height

    long = load_long(runs)
    configs = long["config"].unique().sort().to_list()
    if len(configs) > len(SERIES):
        sys.exit(f"{len(configs)} configurations, but only {len(SERIES)} colours; "
                 "narrow the bench run (e.g. -O, -B/-C)")
    tests = long["test"].unique().sort().to_list()
    run_order = runs["run"].to_list()
    first, last = runs["timestamp"][0], runs["timestamp"][-1]

    # 1. Geometric means, per configuration, over the tests with a positive value in every
    #    plotted run (so a test appearing or disappearing does not move the line).
    run_keys = ["run", "order", "description", "timestamp"]
    positive = long.filter(pl.col("value") > 0)
    complete = (positive.group_by("test", "config", "metric")
                .agg(pl.col("run").n_unique().alias("n"))
                .filter(pl.col("n") == n_runs)
                .drop("n"))
    geo = (positive.join(complete, on=["test", "config", "metric"])
           .group_by(*run_keys, "config", "metric")
           .agg(value=pl.col("value").log().mean().exp(), tests=pl.len())
           .with_columns(std=pl.lit(0.0), lo=pl.col("value"), hi=pl.col("value")))
    geo = with_labels(geo, pl.format("over {} tests", "tests"))

    width = max(360, 70 * n_runs)
    geo_charts = []
    for key, title, unit, _ in METRICS:
        df = geo.filter(pl.col("metric") == key)
        if df.is_empty():
            continue
        n = df["tests"].unique().sort().to_list()
        n_desc = f"{n[0]} tests" if len(n) == 1 else f"{n[0]}–{n[-1]} tests"
        geo_charts.append(line_chart(
            alt, df, title=f"{title} — geometric mean over {n_desc}", unit=unit,
            run_order=run_order, configs=configs, band=False, width=width, height=260,
            name=f"geo_{key}"))

    # 2. Per test, picked from a dropdown. All tests share one dataset; a filter selects one.
    test_df = with_labels(long.with_columns(
        lo=(pl.col("value") - pl.col("std")).clip(lower_bound=0),
        hi=pl.col("value") + pl.col("std"),
    ))

    default_test = "uart-aes" if "uart-aes" in tests else tests[0]
    pick = alt.param(name="test", value=default_test,
                     bind=alt.binding_select(options=tests, name="Test: "))
    test_charts = []
    for key, title, unit, repeated in METRICS:
        df = test_df.filter(pl.col("metric") == key)
        c = line_chart(alt, df, title=title + (" (band: ± 1 std)" if repeated else ""),
                       unit=unit, run_order=run_order, configs=configs, band=repeated,
                       width=width, height=200, name=f"test_{key}")
        test_charts.append(c.transform_filter(alt.datum.test == pick))

    span = f"{n_runs} runs, {first} – {last}"
    page = style(alt.vconcat(
        alt.vconcat(*geo_charts, spacing=36).properties(
            title=alt.Title("Geometric means", subtitle=span, anchor="start", fontSize=16)),
        alt.vconcat(
            alt.hconcat(test_charts[0], test_charts[1], spacing=36),
            alt.hconcat(test_charts[2], test_charts[3], spacing=36),
            spacing=36,
        ).add_params(pick).properties(
            title=alt.Title("Per test", subtitle="Pick the test with the dropdown below the charts",
                            anchor="start", fontSize=16)),
        spacing=56,
    ).resolve_scale(color="shared"))

    args.out.parent.mkdir(parents=True, exist_ok=True)
    page.save(args.out)
    print(f"wrote {args.out} ({n_runs} runs, {len(tests)} tests, {len(configs)} configurations)")

    if args.svg_dir is None:
        return

    # Static SVGs: hovering a point shows its run through a native <title>, no script needed.
    svg_dir = args.svg_dir
    (svg_dir / "tests").mkdir(parents=True, exist_ok=True)
    for (key, *_), chart in zip(METRICS, geo_charts):
        save_svg(style(chart.properties(title=alt.Title(chart.title, subtitle=span))),
                 svg_dir / f"geomean-{key}.svg")
    for t in tests:
        panels = []
        for key, title, unit, repeated in METRICS:
            df = test_df.filter((pl.col("test") == t) & (pl.col("metric") == key))
            panels.append(line_chart(
                alt, df, title=title + (" (band: ± 1 std)" if repeated else ""), unit=unit,
                run_order=run_order, configs=configs, band=repeated, width=width, height=200,
                name=f"svg_{key}"))
        grid = alt.vconcat(
            alt.hconcat(panels[0], panels[1], spacing=36),
            alt.hconcat(panels[2], panels[3], spacing=36),
            spacing=36,
        ).properties(title=alt.Title(t, subtitle=span, anchor="start", fontSize=16))
        save_svg(style(grid), svg_dir / "tests" / f"{t}.svg")
    print(f"wrote {len(geo_charts)} geomean and {len(tests)} per-test SVGs to {svg_dir}")


# --------------------------------------------------------------------------------------------


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("--db", type=Path, default=HERE / "database.ndjson",
                   help="the history database (default: database.ndjson next to this script)")
    sub = p.add_subparsers(dest="cmd", required=True)

    a = sub.add_parser("add", help="append one bench run to the database")
    a.add_argument("bench", type=Path, help="NDJSON output of `vogls-test bench`")
    who = a.add_mutually_exclusive_group(required=True)
    who.add_argument("--name", help="short unique name, used as the x-axis label")
    who.add_argument("--commit", metavar="REV",
                     help="take the name (short hash), description (subject line) and timestamp "
                          "(committer date) from this git commit")
    a.add_argument("--description", help="what this run measures / what changed")
    a.add_argument("--timestamp", help="ISO 8601 time of the run (default: now)")
    a.set_defaults(func=cmd_add)

    pp = sub.add_parser("plot", help="plot the last N runs as an interactive HTML page")
    pp.add_argument("-n", type=int, default=10, help="number of most recent runs (default: 10)")
    pp.add_argument("-o", "--out", type=Path, default=HERE / "history.html",
                    help="output HTML file (default: history.html next to this script)")
    pp.add_argument("--svg-dir", type=Path, default=HERE / "plots",
                    help="also write static SVGs here, with hover tooltips on the points "
                         "(default: plots/ next to this script)")
    pp.add_argument("--no-svg", dest="svg_dir", action="store_const", const=None,
                    help="skip the SVGs")
    pp.set_defaults(func=cmd_plot)

    args = p.parse_args()
    if getattr(args, "n", 1) < 1:
        sys.exit("-n must be at least 1")
    args.func(args)


if __name__ == "__main__":
    main()
