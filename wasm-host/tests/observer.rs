//! The process-wide `HostObserver` sees compiles and guardrail trips. This is
//! a separate test binary because the observer is set once per process.

use std::sync::{Arc, Mutex};

use noetl_wasm_host::{set_observer, HostObserver, PluginKey, PluginLimits, WasmPluginHost};

#[derive(Clone, Default)]
struct Rec(Arc<Mutex<Vec<String>>>);

impl HostObserver for Rec {
    fn plugin_load(&self, phase: &str, _secs: f64) {
        self.0.lock().unwrap().push(format!("load:{phase}"));
    }
    fn limit_trip(&self, limit: &str) {
        self.0.lock().unwrap().push(format!("trip:{limit}"));
    }
}

const SPIN_I32_WAT: &str = r#"
(module
  (func (export "run") (param i32) (result i32)
    (loop $forever (br $forever))
    (i32.const 0)))
"#;

#[test]
fn observer_sees_compiles_and_trips() {
    let rec = Rec::default();
    assert!(set_observer(Box::new(rec.clone())));
    assert!(
        !set_observer(Box::new(Rec::default())),
        "only the first observer is installed"
    );

    let mut h = WasmPluginHost::with_limits(PluginLimits {
        fuel: Some(1_000_000),
        timeout: None,
        max_memory_bytes: None,
    })
    .unwrap();
    let key = PluginKey::new("spin", 1, "sha");
    h.load(&key, SPIN_I32_WAT).unwrap();
    h.load(&key, SPIN_I32_WAT).unwrap(); // cache hit: no second compile
    assert!(h.invoke(&key, 1).is_err());

    let seen = rec.0.lock().unwrap().clone();
    assert_eq!(seen, vec!["load:compile".to_string(), "trip:fuel".to_string()]);
}
