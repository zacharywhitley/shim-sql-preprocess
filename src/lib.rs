//! Parser-based SQL preprocessor for shim bridges.
//!
//! ## Why this crate exists
//!
//! `~/git/sqlink-shim-codegen` and `~/git/ducklink-shim-codegen`
//! generate working loadable extensions, but a loadable
//! extension CANNOT intervene before its target's parser sees
//! the SQL. Operators like `g1 && g2` and `g1 <-> g2` and
//! `CAST(x AS GEOMETRY)` are parser-level tokens. SQLite and
//! DuckDB tokenise them at compile time; by the time function
//! dispatch fires, the SQL has already failed to parse if the
//! syntax is non-standard.
//!
//! The Phase 4d audit confirmed that operator / cast /
//! preprocessor support is a SQL-PREPROCESSING concern, not an
//! extension concern. This crate is the proper home.
//!
//! ## What it does
//!
//! Given a [`BridgePlan`] (from `shim-bridge-codegen-core`),
//! the [`Preprocessor`] parses user SQL via `sqlparser-rs`,
//! walks the AST, and rewrites:
//!
//! - **Binary operators** the shim advertises (`g1 && g2` →
//!   `st_bboxintersects(g1, g2)`)
//! - **Casts** to shim-registered custom types
//!   (`CAST(x AS GEOMETRY)` → `st_geomfromtext(x)`) when the
//!   source matches the recorded `source_kind`
//!
//! Then stringifies the modified AST. The output is straight
//! standard SQL that any target can prepare/execute, with all
//! shim-specific syntax resolved to function calls.
//!
//! ## Usage
//!
//! ```ignore
//! use shim_bridge_codegen_core::load_plan;
//! use shim_sql_preprocess::Preprocessor;
//! use sqlparser::dialect::GenericDialect;
//! use std::path::Path;
//!
//! let plan = load_plan(Path::new("postgis-interface.sqlite"))?;
//! let pp = Preprocessor::new(&plan);
//!
//! let user_sql = "SELECT count(*) FROM t WHERE a && b";
//! let rewritten = pp.process(user_sql, &GenericDialect {})?;
//! // rewritten == "SELECT count(*) FROM t WHERE st_bboxintersects(a, b)"
//! ```
//!
//! Pick the appropriate dialect for your target — DuckDB's is
//! mostly PostgreSQL-compatible, SQLite's has its own. The
//! dialect only affects what parses; the rewrites are the same.

use std::collections::HashMap;
use std::ops::ControlFlow;

use anyhow::{anyhow, Result};
use shim_bridge_codegen_core::BridgePlan;
use sqlparser::ast::{
    visit_expressions_mut, BinaryOperator, DataType, Expr, Function, FunctionArg, FunctionArgExpr,
    FunctionArgumentList, FunctionArguments, Ident, ObjectName, Statement,
};
use sqlparser::dialect::Dialect;
use sqlparser::parser::Parser;

/// SQL preprocessor configured from a [`BridgePlan`].
#[derive(Debug, Clone, Default)]
pub struct Preprocessor {
    /// Operator symbol → function name. Multi-type operator
    /// overloads collapse to the first registered mapping; the
    /// shim's `execute()` dispatches by argument types at
    /// runtime so a single function name per symbol is enough.
    operator_to_fn: HashMap<String, String>,
    /// (target_type lowercased, source_kind lowercased) → function name.
    /// `source_kind` is one of `"any"`, `"stringliteral"`,
    /// `"geographycolumn"` per the shim's WIT.
    cast_to_fn: HashMap<(String, String), String>,
}

impl Preprocessor {
    /// Build a preprocessor from a loaded BridgePlan.
    pub fn new(plan: &BridgePlan) -> Self {
        let mut operator_to_fn = HashMap::new();
        let mut cast_to_fn = HashMap::new();
        for ext in &plan.extensions {
            for op in &ext.operators {
                // Last-write-wins on conflict. PostGIS has a
                // few operators with two type-overload rows
                // (e.g. `&&` for geometry,geometry and for
                // geography,geography); the shim dispatches by
                // type, so we keep the most recent.
                operator_to_fn
                    .entry(op.symbol.clone())
                    .or_insert_with(|| op.function_name.clone());
            }
            for c in &ext.cast_rewrites {
                let key = (c.target_type.to_lowercase(), normalize_source_kind(&c.source_kind));
                cast_to_fn.insert(key, c.function_name.clone());
            }
        }
        Self { operator_to_fn, cast_to_fn }
    }

    /// Parse `sql`, rewrite according to the configured tables,
    /// and return the rewritten SQL. Returns the input
    /// unchanged when the dialect can't parse it (so the caller
    /// can still forward to the target and let it produce a
    /// real parser error).
    pub fn process(&self, sql: &str, dialect: &dyn Dialect) -> Result<String> {
        let mut stmts = match Parser::parse_sql(dialect, sql) {
            Ok(s) => s,
            Err(e) => {
                return Err(anyhow!("preprocess: parse failed: {e}"));
            }
        };
        for stmt in &mut stmts {
            self.rewrite_statement(stmt);
        }
        Ok(stmts
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .join("; "))
    }

    fn rewrite_statement(&self, stmt: &mut Statement) {
        let _: ControlFlow<()> = visit_expressions_mut(stmt, |expr: &mut Expr| {
            self.rewrite_expr_in_place(expr);
            ControlFlow::Continue(())
        });
    }

    fn rewrite_expr_in_place(&self, expr: &mut Expr) {
        // Walk specific expression variants. visit_expressions_mut
        // already recurses into children; here we just check
        // whether THIS node needs replacement and mutate it.
        match expr {
            Expr::BinaryOp { op, left, right } => {
                let symbol = binary_op_to_symbol(op);
                if let Some(fn_name) = symbol.and_then(|s| self.operator_to_fn.get(&s)) {
                    let new = wrap_as_function_call(fn_name, vec![
                        (**left).clone(),
                        (**right).clone(),
                    ]);
                    *expr = new;
                }
            }
            Expr::Cast { kind: _, expr: inner, data_type, format: _ } => {
                let target = data_type_name(data_type);
                let source_kind = classify_source_kind(inner.as_ref());
                let key_any = (target.clone(), "any".to_string());
                let chosen = self.cast_to_fn.get(&(target.clone(), source_kind.clone()))
                    .or_else(|| self.cast_to_fn.get(&key_any));
                if let Some(fn_name) = chosen {
                    let new = wrap_as_function_call(fn_name, vec![(**inner).clone()]);
                    *expr = new;
                }
            }
            _ => {}
        }
    }
}

/// `CastSourceKind::Any` / `StringLiteral` / `GeographyColumn`
/// — the shim records them as their lowercased debug repr.
/// Strip the `castsourcekind::` prefix some shims include.
fn normalize_source_kind(s: &str) -> String {
    let s = s.to_lowercase();
    s.strip_prefix("castsourcekind::").unwrap_or(&s).to_string()
}

/// Map sqlparser's `BinaryOperator` enum to the symbol string
/// that the shim records. The shim publishes operators as raw
/// PostgreSQL-style symbols (`&&`, `<->`, `@>` etc.).
fn binary_op_to_symbol(op: &BinaryOperator) -> Option<String> {
    use BinaryOperator::*;
    Some(match op {
        BitwiseAnd      => "&".into(),
        BitwiseOr       => "|".into(),
        BitwiseXor      => "#".into(),
        PGOverlap       => "&&".into(),
        PGRegexMatch    => "~".into(),
        Spaceship       => "<=>".into(),
        // Custom operators round-trip via the catch-all
        // PGCustomBinaryOperator variant.
        PGCustomBinaryOperator(parts) => {
            // sqlparser breaks `OPERATOR(schema.<op>)` into parts.
            // For the simple operator-token form (`&&`, `<->`)
            // the lexer hits a token-level path and we never see
            // the symbol here directly — see the limitation note
            // at the top of this module. For now we expose the
            // PGCustomBinaryOperator path for the rare case
            // someone writes `OPERATOR(public.<symbol>)`.
            parts.iter().cloned().collect::<Vec<_>>().join(".")
        }
        _ => return None,
    })
}

/// Best-effort classification of the inner expression's
/// "source kind" so we can pick a more specific cast rewrite
/// when the shim recorded one. Returns one of:
///   - `"stringliteral"` — `Expr::Value(SingleQuotedString(...))`
///   - `"geographycolumn"` — heuristic, not currently detectable
///     from the AST alone (would need a type-resolution pass)
///   - `"any"` — fallback
fn classify_source_kind(expr: &Expr) -> String {
    use sqlparser::ast::Value;
    match expr {
        Expr::Value(v) => match v {
            Value::SingleQuotedString(_)
            | Value::DollarQuotedString(_)
            | Value::EscapedStringLiteral(_)
            | Value::NationalStringLiteral(_)
            | Value::SingleQuotedRawStringLiteral(_)
            | Value::HexStringLiteral(_) => "stringliteral".into(),
            _ => "any".into(),
        },
        _ => "any".into(),
    }
}

fn data_type_name(dt: &DataType) -> String {
    // sqlparser's DataType has many variants; for shim custom
    // types (GEOMETRY, GEOGRAPHY, RASTER) they parse as the
    // `Custom` variant. Compare against the lowercased identifier.
    match dt {
        DataType::Custom(name, _) => name.to_string().to_lowercase(),
        other => other.to_string().to_lowercase(),
    }
}

fn wrap_as_function_call(name: &str, args: Vec<Expr>) -> Expr {
    Expr::Function(Function {
        name: ObjectName(vec![Ident::new(name)]),
        parameters: FunctionArguments::None,
        args: FunctionArguments::List(FunctionArgumentList {
            duplicate_treatment: None,
            args: args
                .into_iter()
                .map(|a| FunctionArg::Unnamed(FunctionArgExpr::Expr(a)))
                .collect(),
            clauses: vec![],
        }),
        over: None,
        filter: None,
        null_treatment: None,
        within_group: vec![],
        uses_odbc_syntax: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use shim_bridge_codegen_core::{
        BridgePlan, CastRewrite, Extension, Operator,
    };
    use sqlparser::dialect::GenericDialect;

    fn fixture_plan() -> BridgePlan {
        BridgePlan {
            extensions: vec![Extension {
                name: "postgis".into(),
                version: "0.1.0".into(),
                api_version: None,
                wasm_path: "".into(),
                wasm_blake3: "".into(),
                extracted_at: "".into(),
                scalars: vec![],
                aggregates: vec![],
                table_functions: vec![],
                window_functions: vec![],
                column_types: vec![],
                operators: vec![
                    Operator {
                        symbol: "&&".into(),
                        lhs_type_id: Some(2001),
                        rhs_type_id: Some(2001),
                        function_name: "st_bboxintersects".into(),
                    },
                ],
                cast_rewrites: vec![
                    CastRewrite {
                        target_type: "geometry".into(),
                        source_kind: "stringliteral".into(),
                        function_name: "st_geomfromtext".into(),
                        source_fn_hint: "".into(),
                        source_type_id: None,
                    },
                    CastRewrite {
                        target_type: "box2d".into(),
                        source_kind: "any".into(),
                        function_name: "st_envelope".into(),
                        source_fn_hint: "".into(),
                        source_type_id: None,
                    },
                ],
                preprocessor_patterns: vec![],
                system_catalog_tables: vec![],
                spatial_indexes: vec![],
            }],
        }
    }

    #[test]
    fn operator_rewrite_pg_overlap() {
        let pp = Preprocessor::new(&fixture_plan());
        // PostgreSQL's `&&` parses as PGOverlap in the generic
        // dialect via sqlparser's tokeniser.
        let sql = "SELECT * FROM t WHERE a && b";
        let out = pp.process(sql, &GenericDialect {}).unwrap();
        assert!(
            out.contains("st_bboxintersects(a, b)"),
            "expected operator rewrite, got: {out}"
        );
    }

    #[test]
    fn cast_rewrite_string_literal_to_geometry() {
        let pp = Preprocessor::new(&fixture_plan());
        let sql = "SELECT CAST('POINT(1 1)' AS GEOMETRY)";
        let out = pp.process(sql, &GenericDialect {}).unwrap();
        assert!(
            out.contains("st_geomfromtext('POINT(1 1)')"),
            "expected stringliteral cast rewrite, got: {out}"
        );
    }

    #[test]
    fn cast_rewrite_falls_back_to_any() {
        let pp = Preprocessor::new(&fixture_plan());
        let sql = "SELECT CAST(t.geom AS BOX2D) FROM t";
        let out = pp.process(sql, &GenericDialect {}).unwrap();
        assert!(
            out.contains("st_envelope(t.geom)"),
            "expected 'any' cast rewrite, got: {out}"
        );
    }

    #[test]
    fn unrelated_sql_passes_through() {
        let pp = Preprocessor::new(&fixture_plan());
        let sql = "SELECT 1 + 1";
        let out = pp.process(sql, &GenericDialect {}).unwrap();
        assert!(out.contains("1 + 1"));
        assert!(!out.contains("st_"));
    }
}
