import polars as pl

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
