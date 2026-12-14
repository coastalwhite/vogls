import json
import polars as pl
from io import StringIO

benchSchema = pl.Schema(
    {
        "name": pl.String(),
        "path": pl.String(),
        "skipped": pl.String(),
        "configs": pl.List(
            pl.Struct(
                {
                    "backend": pl.Enum(["bytecode", "clif"]),
                    "mode": pl.Enum(["tv", "fv"]),
                    "opt_rounds": pl.UInt32(),
                    "compile_time": pl.List(pl.Float64()),
                    "run_time": pl.List(pl.Float64()),
                    "vir_instructions": pl.UInt64(),
                    "events": pl.UInt64(),
                    "error": pl.String(),
                }
            )
        ),
    }
)

def cmp(start: str, end: str) -> pl.DataFrame:
    start = pl.read_ndjson(StringIO(start), schema=benchSchema)
    end = pl.read_ndjson(StringIO(end), schema=benchSchema)

    start = start.drop('path').filter(pl.col.skipped.is_null())
    end = end.drop('path').filter(pl.col.skipped.is_null())

    start = start.explode('configs').unnest('configs')
    end = end.explode('configs').unnest('configs')

    lr = start.join(end, on=['name', 'mode', 'backend', 'opt_rounds'])
    
    js_rows = [
        {
            "name": r["name"],
            "backend": r["backend"],
            "opt": r["opt_rounds"],
            "mode": r["mode"],
            "start": {
                "ctime": r["compile_time"],
                "rtime": r["run_time"],
                "vir": r["vir_instructions"],
                "events": r["events"],
            },
            "end": {
                "ctime": r["compile_time_right"],
                "rtime": r["run_time_right"],
                "vir": r["vir_instructions_right"],
                "events": r["events_right"],
            },
        }
        for r in lr.iter_rows(named=True)
    ]
    print("const rows = [")
    for r in js_rows:
        print(f"\t{json.dumps(r)},")
    print("];")


with open("a.ndjson", "r") as text_file:
    start = text_file.read()

with open("b.ndjson", "r") as text_file:
    end = text_file.read()

cmp(start, end)

    
