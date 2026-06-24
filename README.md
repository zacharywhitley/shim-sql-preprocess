# shim-sql-preprocess

Parser-based SQL preprocessor for DataFission shim bridges.

## Why this exists

[`sqlink-shim-codegen`](https://github.com/zacharywhitley/sqlink-shim-codegen)
and [`ducklink-shim-codegen`](https://github.com/zacharywhitley/ducklink-shim-codegen)
generate working loadable extensions for SQLite and DuckDB, but
a loadable extension can't intervene before its target's parser
sees the SQL. Operators like `g1 && g2`, `g1 <-> g2`, and
`CAST(x AS GEOMETRY)` are parser-level tokens. By the time
function dispatch fires, the SQL has already failed to parse
if the syntax is non-standard.

The Phase 4d audit confirmed that operator / cast /
preprocessor support is a SQL-PREPROCESSING concern, not an
extension concern. This crate is the proper home.

## What it does

Given a `BridgePlan` (from
[`shim-bridge-codegen-core`](https://github.com/zacharywhitley/shim-bridge-codegen-core)),
parses user SQL via `sqlparser-rs`, walks the AST, and
rewrites:

- **Binary operators** the shim advertises:
  `g1 && g2` → `st_bboxintersects(g1, g2)`
- **Casts** to shim-registered custom types:
  `CAST(x AS GEOMETRY)` → `st_geomfromtext(x)` when the
  source expression matches the recorded `source_kind`

Then stringifies the modified AST. The output is straight
standard SQL that any target can prepare/execute, with all
shim-specific syntax resolved to function calls.

## Usage

```rust
use shim_bridge_codegen_core::load_plan;
use shim_sql_preprocess::Preprocessor;
use sqlparser::dialect::GenericDialect;

let plan = load_plan(Path::new("postgis-interface.sqlite"))?;
let pp = Preprocessor::new(&plan);

let user_sql = "SELECT count(*) FROM t WHERE a && b";
let rewritten = pp.process(user_sql, &GenericDialect {})?;
// rewritten contains: SELECT count(*) FROM t WHERE st_bboxintersects(a, b)
```

Pick the appropriate dialect for your target — DuckDB's is
mostly PostgreSQL-compatible, SQLite's has its own. The
dialect only affects what parses; the rewrites are the same.

## Status

4 unit tests pass:

- `operator_rewrite_pg_overlap`: `a && b` →
  `st_bboxintersects(a, b)`
- `cast_rewrite_string_literal_to_geometry`:
  `CAST('POINT(1 1)' AS GEOMETRY)` → `st_geomfromtext('POINT(1 1)')`
- `cast_rewrite_falls_back_to_any`:
  `CAST(t.geom AS BOX2D)` → `st_envelope(t.geom)`
- `unrelated_sql_passes_through`: SQL without shim symbols
  goes through unchanged

## Known limitations

- Many PostGIS operators (`&&&`, `<->`, `<#>`, etc.) are
  PostgreSQL-specific tokens. sqlparser-rs's tokeniser handles
  some via `BinaryOperator::PGOverlap` (`&&`),
  `PGRegexMatch` (`~`), etc., but others lex as individual
  tokens that don't compose. `binary_op_to_symbol` in
  `src/lib.rs` covers the ones sqlparser-rs exposes today.
  Operators that don't lex cleanly need either an upstream
  sqlparser-rs change or a pre-pass that tokenises and
  substitutes them as function calls before parsing.
- `classify_source_kind` is best-effort. It correctly
  identifies `stringliteral` (the `Expr::Value(SingleQuotedString)`
  case) but `geographycolumn` requires a type-resolution pass
  that this crate doesn't do — it would need the target's
  catalog. Casts whose recorded `source_kind` is `"geographycolumn"`
  currently fall through to the `"any"` rewrite if one exists,
  otherwise pass through unchanged.

## How per-target codegens use this

Both `sqlink-shim-codegen` and `ducklink-shim-codegen` produce
generated bridge crates. Host applications using those bridges
should:

1. At app start, read the shim interface DB into a
   `BridgePlan` (one-shot, ~ms).
2. Construct a `Preprocessor` (also one-shot).
3. Pass every user SQL through `pp.process(sql, &dialect)`
   before handing it to the target's `prepare` / `execute`.

The preprocessor is single-threaded by construction (no
internal mutability); wrap in `Arc` for shared use.
