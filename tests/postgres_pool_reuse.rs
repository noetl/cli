//! `kind: postgres` connection pools across steps and runs, through the CLI
//! runner and the process-wide pool cache (`noetl_executor::postgres_pools`).
//!
//! No database needed: nothing listens on 127.0.0.1:1, so every step fails to
//! connect, but noetl-tools creates (and caches) the pool before its first
//! connection attempt.  This is the only test in its binary, so nothing else
//! touches the process-wide cache.

use noetl::PlaybookRunner;
use noetl_executor::postgres_pools;
use std::collections::HashMap;

fn run(dir: &std::path::Path, password: &str) -> String {
    let path = dir.join(format!("pool-{password}.yaml"));
    std::fs::write(
        &path,
        format!(
            r#"apiVersion: noetl.io/v2
kind: Playbook
metadata: {{ name: pg_pool_reuse }}
workflow:
  - step: start
    tool:
      kind: postgres
      connection_string: "postgresql://u:{password}@127.0.0.1:1/d"
      command: "SELECT 1"
"#
        ),
    )
    .unwrap();
    let err = PlaybookRunner::new(path)
        .with_variables(HashMap::new())
        .with_quiet(true)
        .run()
        .expect_err("nothing listens on port 1");
    let msg = format!("{err:#}");
    assert!(!msg.contains(password), "the password leaked: {msg}");
    msg
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_mode_clears_pools_and_a_long_lived_holder_keeps_them() {
    let dir = std::env::temp_dir().join(format!("noetl-pg-pool-reuse-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    // `noetl run`: the run's pools are dropped when it ends (here: with an error).
    assert_eq!(postgres_pools::pool_count(), 0);
    run(&dir, "pw-one-7f3a");
    assert_eq!(postgres_pools::pool_count(), 0, "run end must clear the pools");

    // `noetl serve` holds a guard for its lifetime: pools outlive each run,
    // one per distinct resolved parameter set (password included).
    let serve = postgres_pools::begin_run();
    run(&dir, "pw-one-7f3a");
    assert_eq!(postgres_pools::pool_count(), 1);
    run(&dir, "pw-one-7f3a");
    assert_eq!(postgres_pools::pool_count(), 1, "same parameters must reuse the pool");
    run(&dir, "pw-two-9c1b");
    assert_eq!(
        postgres_pools::pool_count(),
        2,
        "another password must get its own pool"
    );
    drop(serve);
    assert_eq!(postgres_pools::pool_count(), 0);

    std::fs::remove_dir_all(&dir).ok();
}
