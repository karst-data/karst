use std::env;
use std::fs;
use std::path::Path;
use std::process;

mod cmd;
mod common;

use crate::cmd::bundle::{cmd_compile, cmd_contract};
use crate::cmd::dialects::{cmd_migrate, cmd_plugin, cmd_transpile};
use crate::cmd::ops::{
    cmd_cancel_step, cmd_catalog_push, cmd_catalog_sync, cmd_drift, cmd_exec_step,
    cmd_export_steps, cmd_gc, cmd_stream_load,
};
use crate::cmd::plan::{cmd_apply, cmd_audit, cmd_explain, cmd_plan, cmd_render, cmd_test};
use crate::cmd::project::{
    cmd_catalog_export, cmd_ci_check, cmd_dag, cmd_docs, cmd_impact, cmd_init, cmd_inspect,
    cmd_lineage, cmd_lint, cmd_stats, cmd_validate,
};
use crate::cmd::state::{
    cmd_diff, cmd_envs, cmd_expire_env, cmd_history, cmd_rollback, cmd_status, cmd_table_diff,
};
use crate::cmd::syntax::{cmd_check, cmd_deps, cmd_fmt, cmd_parse};

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.len() == 1 && matches!(args[0].as_str(), "--version" | "-V" | "version") {
        println!("karst {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if args.is_empty() || matches!(args[0].as_str(), "--help" | "-h" | "help") {
        print_usage();
        return;
    }

    let subcmd = args[0].as_str();
    if subcmd == "status" {
        cmd_status(&args[1..]);
        return;
    }
    if subcmd == "envs" {
        cmd_envs(&args[1..]);
        return;
    }
    if subcmd == "diff" {
        cmd_diff(&args[1..]);
        return;
    }
    if subcmd == "table-diff" {
        cmd_table_diff(&args[1..]);
        return;
    }
    if subcmd == "history" {
        cmd_history(&args[1..]);
        return;
    }
    if subcmd == "rollback" {
        cmd_rollback(&args[1..]);
        return;
    }
    if subcmd == "expire-env" {
        cmd_expire_env(&args[1..]);
        return;
    }
    if subcmd == "catalog-sync" {
        cmd_catalog_sync(&args[1..]);
        return;
    }
    if subcmd == "catalog-push" {
        cmd_catalog_push(&args[1..]);
        return;
    }
    if subcmd == "drift" {
        cmd_drift(&args[1..]);
        return;
    }
    if subcmd == "exec-step" {
        cmd_exec_step(&args[1..]);
        return;
    }
    if subcmd == "gc" {
        cmd_gc(&args[1..]);
        return;
    }
    if subcmd == "cancel-step" {
        cmd_cancel_step(&args[1..]);
        return;
    }
    if subcmd == "plugin" {
        cmd_plugin(&args[1..]);
        return;
    }
    if subcmd == "contract" {
        cmd_contract(&args[1..]);
        return;
    }
    if subcmd == "lsp" {
        cmd_lsp();
        return;
    }

    let Some(path) = args.get(1) else {
        eprintln!("error: missing path argument for `{subcmd}`");
        eprint_usage();
        process::exit(2);
    };

    match subcmd {
        "init" => {
            cmd_init(Path::new(path));
            return;
        }
        "dag" => {
            cmd_dag(Path::new(path), &args[2..]);
            return;
        }
        "docs" => {
            cmd_docs(Path::new(path), &args[2..]);
            return;
        }
        "catalog-export" => {
            cmd_catalog_export(Path::new(path), &args[2..]);
            return;
        }
        "validate" => {
            cmd_validate(Path::new(path), &args[2..]);
            return;
        }
        "ci-check" => {
            cmd_ci_check(Path::new(path), &args[2..]);
            return;
        }
        "impact" => {
            cmd_impact(Path::new(path), &args[2..]);
            return;
        }
        "lint" => {
            cmd_lint(Path::new(path), &args[2..]);
            return;
        }
        "stats" => {
            cmd_stats(Path::new(path), &args[2..]);
            return;
        }
        "compile" => {
            cmd_compile(Path::new(path), &args[2..]);
            return;
        }
        "migrate" => {
            cmd_migrate(Path::new(path), &args[2..]);
            return;
        }
        "plan" => {
            cmd_plan(Path::new(path), &args[2..]);
            return;
        }
        "apply" => {
            cmd_apply(Path::new(path), &args[2..]);
            return;
        }
        "test" => {
            cmd_test(Path::new(path), &args[2..]);
            return;
        }
        "audit" => {
            cmd_audit(Path::new(path), &args[2..]);
            return;
        }
        "export-steps" => {
            cmd_export_steps(Path::new(path), &args[2..]);
            return;
        }
        "lineage" => {
            let Some(target) = args.get(2) else {
                eprintln!("error: `lineage` requires `<model>.<column>`");
                eprint_usage();
                process::exit(2);
            };
            cmd_lineage(Path::new(path), target, &args[3..]);
            return;
        }
        "render" => {
            cmd_render(Path::new(path), &args[2..]);
            return;
        }
        "stream-load" => {
            cmd_stream_load(Path::new(path), &args[2..]);
            return;
        }
        "fmt" => {
            cmd_fmt(Path::new(path), &args[2..]);
            return;
        }
        "inspect" => {
            cmd_inspect(Path::new(path), &args[2..]);
            return;
        }
        "explain" => {
            cmd_explain(Path::new(path), &args[2..]);
            return;
        }
        _ => {}
    }

    let source = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("error: failed to read `{path}`: {err}");
            process::exit(1);
        }
    };

    match subcmd {
        "parse" => cmd_parse(path, &source, &args[2..]),
        "deps" => cmd_deps(path, &source),
        "check" => cmd_check(path, &source),
        "transpile" => cmd_transpile(path, &source, &args[2..]),
        other => {
            eprintln!("error: unknown subcommand `{other}`");
            eprint_usage();
            process::exit(2);
        }
    }
}

fn cmd_lsp() {
    if let Err(err) = karst_lsp::run_stdio_server() {
        eprintln!("lsp error: {err}");
        process::exit(1);
    }
}

const USAGE: &str = "karst — Doris 4.x + Gravitino Iceberg SQL compiler & transformation CLI\n\n\
USAGE:\n  \
  karst --version | -V | version\n  \
  karst --help    | -h | help\n  \
  karst parse   <file> [--var KEY=VAL]\n  \
  karst fmt     <file|dir> [--check | --write]\n  \
  karst deps    <file>\n  \
  karst check   <file>\n  \
  karst init    <project_dir>\n  \
  karst dag     <project_dir> [--select <sel>] [--env <env>] [--var KEY=VAL] [--dot | --json]\n  \
  karst docs    <project_dir> [--select <sel>] [--env <env>] [--var KEY=VAL] [--format <md|json>] [--out <file>]\n  \
  karst inspect <project_dir> [--model <name>] [--env <env>] [--var KEY=VAL] [--json]\n  \
  karst validate <project_dir> [--env <env>] [--var KEY=VAL] [--plugin <file.wasm>] [--json]\n  \
  karst ci-check <project_dir> [--env <env>] [--var KEY=VAL] [--plugin <file.wasm>] [--check-fmt] [--json]\n  \
  karst impact   <project_dir> --changed <path_or_model> [--changed <...>] [--env <env>] [--var KEY=VAL] [--json]\n  \
  karst lint     <project_dir|dir|file> [--doris-policy] [--forbid-types <csv>] [--tenant-schema-pattern <pat>] [--allowed-global-schemas <csv>] [--ignore-files <glob[,glob...]>]... [--ignore-rule <RULE:glob[,RULE:glob...]>]... [--env <env>] [--var KEY=VAL] [--strict] [--json]\n  \
  karst compile  <project_dir> --bundle [--preserve-vars <csv>] [--migrations-root <dir>]... [--ddl-dir <dir>]... [--upstream-manifest <manifest.json>]... [--iceberg-catalog <name>]... [--retired <file.toml>] [--bundle-name <name>] [--tier <tier>] [--plane <plane>] [--select <sel>] [--env <env>] [--var KEY=VAL] [--out <dir>] [--json]\n  \
  karst contract <check|snapshot> <project_dir|manifest.json> [--baseline <lock.json>] [--out <lock.json>] [--preserve-vars <csv>] [--migrations-root <dir>]... [--ddl-dir <dir>]... [--upstream-manifest <manifest.json>]... [--iceberg-catalog <name>]... [--tier <tier>] [--strict] [--env <env>] [--var KEY=VAL] [--json]\n  \
  karst stats    <project_dir> [--env <env>] [--var KEY=VAL] [--json]\n  \
  karst migrate  <input_dir> --from <spark|hive|postgres|trino|snowflake|bigquery|clickhouse|duckdb|mysql|redshift|tsql|oracle|databricks|sqlite|starrocks|doris> [--out <dir> | --dry-run] [--json]\n  \
  karst plan    <project_dir> [--env <env>] [--var KEY=VAL] [--state <db|postgres://...>] [--select <sel>] [--live-ddl-dir <dir>] [--start <ts>] [--end <ts>] [--cutoff <ts>] [--evict-hot-before <ts>] [--restate] [--forward-only] [--effective-from <ts>] [--dev-preview-intervals <n>] [--strategy <doris_view|iceberg_wap>] [--plugin <file.wasm>] [--json]\n  \
  karst explain <project_dir> [--env <env>] [--var KEY=VAL] [--select <sel>] [--state <db|postgres://...>] [--json]\n  \
  karst apply   <project_dir> [--env <env>] [--var KEY=VAL] --state <db|postgres://...> [--select <sel>] [--live-ddl-dir <dir>] [--online-alter] [--start <ts>] [--end <ts>] [--cutoff <ts>] [--evict-hot-before <ts>] [--restate] [--forward-only] [--effective-from <ts>] [--dev-preview-intervals <n>] [--strategy <doris_view|iceberg_wap>] [--ttl <secs>] [--gravitino <url>] --dry-run\n  \
  karst status  --state <db|postgres://...> [--env <env>]\n  \
  karst envs    --state <db|postgres://...>\n  \
  karst diff    --state <db|postgres://...> --from <env_a> --to <env_b> [--json]\n  \
  karst table-diff --source <tbl_a> --target <tbl_b> --key <k1[,k2]> [--columns <c1,c2>] [--where <pred>] <--render-only | --dry-run | --doris-host <h> ...> [--json]\n  \
  karst history --state <db|postgres://...> [--env <env>] [--limit <n>]\n  \
  karst rollback --state <db|postgres://...> [--env <env>] [--to-plan <id>] [--strategy <doris_view|iceberg_wap>] [--dry-run | --doris-host <h> ...]\n  \
  karst expire-env --state <db|postgres://...> --env <env> [--ttl <secs>]\n  \
  karst lineage      <project_dir> <model>.<column> [--upstream | --downstream | --both] [--env <env>] [--var KEY=VAL] [--json]\n  \
  karst render       <project_dir> [--env <env>] [--var KEY=VAL] [--state <db|postgres://...>] [--select <sel>] [--live-ddl-dir <dir>] [--start <ts>] [--end <ts>] [--cutoff <ts>] [--restate] [--forward-only] [--effective-from <ts>] [--dev-preview-intervals <n>] [--strategy <doris_view|iceberg_wap>]\n  \
  karst catalog-sync <--gravitino <url> --metalake <ml> --catalog <cat> --schema <sch> [--tls-mode <m>] [--ca-cert <pem>] [--oauth-token-url <url> --oauth-client-id <id> --oauth-client-secret <sec> [--oauth-scope <s>]] | --doris-host <h> --schema <sch> [--doris-tls <m>] [--doris-ca-cert <pem>] [--doris-auth <auto|native|sha2|jwt>] [--doris-token <tok>] | [--ddl-dir <dir_or_file>]... [--atlas-hcl-dir <dir_or_file>]... [--proto-dir <dir_or_file>]... [--var KEY=VAL] [--iceberg-catalog <name>] [--jdbc-catalog <name>]> [--out <catalog.toml>]\n  \
  karst catalog-push [<project_dir>] [--include-sources] [--include-schema] [--upstream-manifest <manifest.json>]... [--migrations-root <dir>]... [--proto-dir <dir>]... [--atlas-hcl-dir <dir>]... [--ddl-dir <dir>]... [--metalake <ml>] [--catalog <cat>] [--schema <sch>] [--env <env>] [--var KEY=VAL] [--diff] [--ignore-missing] [--max-column-comment-len <n>] <--dry-run | --gravitino <url> [--user <u>] [--token <tok>] [--tls-mode <m>] [--ca-cert <pem>] [--oauth-token-url <url> --oauth-client-id <id> --oauth-client-secret <sec> [--oauth-scope <s>]]> [--json] [--out <file.json>]\n  \
  karst catalog-export <project_dir> [--format <catalog-graph|openlineage>] [--namespace <ns>] [--upstream-manifest <manifest.json>]... [--env <env>] [--var KEY=VAL] [--out <file.json>]\n  \
  karst drift        (<project_dir> --model <name> [--env <env>] [--var KEY=VAL] <--live-ddl <sql_file> | --doris-host <h> ... | [--proto-dir <dir>]... [--atlas-hcl-dir <dir>]... [--contract-catalog <toml>]> | <--proto-dir <dir> | --atlas-hcl-dir <dir> | --contract-catalog <toml>> <--ddl-dir <dir>>... [--var KEY=VAL] [--ignore-tables <csv>]) [--strict] [--json]\n  \
  karst test         <project_dir> [--test <name>] [--env <env>] [--var KEY=VAL] [--render-only | --doris-host <h> ...]\n  \
  karst audit        <project_dir> [--model <name>] [--env <env>] [--var KEY=VAL] [--state <db|postgres://...>] [--json] <--render-only | --dry-run | --doris-host <h> ...>\n  \
  karst export-steps <project_dir> [--env <env>] [--var KEY=VAL] [--state <db|postgres://...>] [--select <sel>] [--live-ddl-dir <dir>] [--start <ts>] [--end <ts>] [--restate] [--forward-only] [--effective-from <ts>] [--dev-preview-intervals <n>] [--strategy <doris_view|iceberg_wap>] [--evict-hot-before <ts>] [--plugin <file.wasm>] [--workflow-id <id>] [--cutoff <ts>] [--task-queue <q>]\n  \
  karst exec-step    --payload <json_file> [--project <dir>] [--env <env>] [--var KEY=VAL] [--state <db|postgres://...>] [--emit-events] [--dry-run | --doris-host <h> ...]\n  \
  karst stream-load  <file> --database <db> --table <tbl> [--format <csv|json>] [--separator <sep>] [--columns <c1,c2>] [--label <lbl>] [--fe-host <h>] [--fe-port <8030>] [--tls-mode <m>] [--ca-cert <pem>] [--token <tok>] [--dry-run]\n  \
  karst gc           --state <db|postgres://...> [--keep-recent <n>] [--dry-run | --doris-host <h> ...]\n  \
  karst cancel-step  <--connection-id <id> | --query-tag <tag>> [--dry-run | --doris-host <h> ...]\n  \
  karst transpile    <file> --from <spark|hive|postgres|trino|snowflake|bigquery|clickhouse|duckdb|mysql|redshift|tsql|oracle|databricks|sqlite|starrocks|doris> [--explain] [--out <file>]\n  \
  karst plugin       <inspect|lint|eval-macro|init-sample> [options]\n  \
  karst lsp          (run JSON-RPC 2.0 Language Server over stdio)";

fn print_usage() {
    println!("{USAGE}");
}

fn eprint_usage() {
    eprintln!("{USAGE}");
}
