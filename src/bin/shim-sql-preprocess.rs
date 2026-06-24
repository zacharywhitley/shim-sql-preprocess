//! CLI wrapper around `shim_sql_preprocess::Preprocessor`.
//!
//! Reads a `BridgePlan` from a shim-interface SQLite database
//! and rewrites the user SQL on stdin / `--sql` so loadable
//! bridges can dispatch shim-registered function names that the
//! target's parser doesn't recognise (e.g. `a && b`,
//! `CAST(x AS GEOMETRY)`).
//!
//! Usage examples:
//!
//!   echo 'SELECT a && b FROM t' | shim-sql-preprocess \
//!       --interface postgis-interface.sqlite --dialect duckdb
//!
//!   shim-sql-preprocess --interface postgis-interface.sqlite \
//!       --dialect sqlite --sql "SELECT CAST('POINT(1 1)' AS GEOMETRY)"

use std::io::{self, Read};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::Parser;
use shim_bridge_codegen_core::load_plan;
use shim_sql_preprocess::Preprocessor;
use sqlparser::dialect::{Dialect, DuckDbDialect, GenericDialect, PostgreSqlDialect, SQLiteDialect};

#[derive(Parser, Debug)]
#[command(
    name = "shim-sql-preprocess",
    about = "Rewrite operator + cast expressions per a BridgePlan."
)]
struct Args {
    /// Path to the shim-interface SQLite database.
    #[arg(long)]
    interface: PathBuf,

    /// SQL dialect for parsing. Only affects what parses; the
    /// rewrites are the same.
    #[arg(long, default_value = "duckdb")]
    dialect: DialectArg,

    /// SQL to process. If absent, read from stdin.
    #[arg(long)]
    sql: Option<String>,
}

#[derive(Clone, Debug, clap::ValueEnum)]
enum DialectArg {
    Duckdb,
    Sqlite,
    Postgres,
    Generic,
}

impl DialectArg {
    fn pick(&self) -> Box<dyn Dialect> {
        match self {
            DialectArg::Duckdb => Box::new(DuckDbDialect {}),
            DialectArg::Sqlite => Box::new(SQLiteDialect {}),
            DialectArg::Postgres => Box::new(PostgreSqlDialect {}),
            DialectArg::Generic => Box::new(GenericDialect {}),
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("shim-sql-preprocess: {e:#}");
            ExitCode::from(1)
        }
    }
}

fn run() -> Result<()> {
    let args = Args::parse();
    let plan = load_plan(&args.interface)
        .with_context(|| format!("loading {}", args.interface.display()))?;
    let pp = Preprocessor::new(&plan);

    let sql = match args.sql {
        Some(s) => s,
        None => {
            let mut buf = String::new();
            io::stdin()
                .read_to_string(&mut buf)
                .context("reading SQL from stdin")?;
            buf
        }
    };

    let dialect = args.dialect.pick();
    let rewritten = pp.process(&sql, &*dialect).context("preprocessing")?;
    print!("{rewritten}");
    Ok(())
}
