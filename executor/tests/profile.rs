//! `noetl_executor::profile`.  Its own test binary: the counters are
//! process-wide, so no other test may render or dispatch while it runs.

use noetl_executor::profile::{enable, reset, span, Phase, Report};
use std::time::{Duration, Instant};

fn get(r: &Report, p: Phase) -> (Duration, u64) {
    r.phases
        .iter()
        .find(|(q, _, _)| *q == p)
        .map(|(_, d, c)| (*d, *c))
        .unwrap()
}

#[test]
fn spans_record_exclusive_time_once_enabled() {
    reset();
    {
        let _s = span(Phase::Render);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        get(&Report::snapshot(Duration::ZERO), Phase::Render).1,
        0,
        "off: nothing recorded"
    );

    enable();
    let started = Instant::now();
    {
        let _outer = span(Phase::ToolIo);
        std::thread::sleep(Duration::from_millis(5));
        {
            let _inner = span(Phase::Render);
            std::thread::sleep(Duration::from_millis(5));
        }
        {
            // Same phase nested: time, but not a second call.
            let _again = span(Phase::ToolIo);
        }
    }
    let wall = started.elapsed();
    let r = Report::snapshot(wall);
    let (tool, tool_calls) = get(&r, Phase::ToolIo);
    let (render, render_calls) = get(&r, Phase::Render);
    assert_eq!((tool_calls, render_calls), (1, 1));
    assert!(render >= Duration::from_millis(5), "{render:?}");
    assert!(tool >= Duration::from_millis(5), "{tool:?}");
    // Exclusive accounting: the nested render is charged to render only, so
    // the phases never add up to more than the wall time around them.
    assert!(tool + render <= wall, "{tool:?} + {render:?} > {wall:?}");
    let text = r.render();
    for label in [
        "profile:",
        "read",
        "parse + validate",
        "render",
        "conditions",
        "tool I/O",
        "runner other",
    ] {
        assert!(text.contains(label), "{label}: {text}");
    }
}
