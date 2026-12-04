//! Dev-only evaluation hook: re-scores a saved cloud bench run with the
//! single-provider fixes, with no API call.
//!
//! Reads a `tools/local-asr/cloud_bench.py` RUN json on stdin and writes the
//! same json to stdout with each row's `text` passed through
//! `voisu_core::apply_single_provider_fixes`, the function the daemon runs on
//! a Nari Labs or AssemblyAI Transcript before formatting. Rows whose `text`
//! is not a string are left alone. Object keys come out sorted. A summary
//! (rows, rows changed, slowest row) goes to stderr.
//!
//! ```text
//! cargo run -p voisu-core --example single_provider_fixes < run.json > fixed.json
//! ```

use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

use serde_json::Value;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = String::new();
    io::stdin().read_to_string(&mut input)?;
    let mut run: Value = serde_json::from_str(&input)?;
    let rows = run
        .get_mut("rows")
        .and_then(Value::as_array_mut)
        .ok_or("the input has no `rows` array")?;

    let (mut seen, mut changed) = (0usize, 0usize);
    let mut slowest = Duration::ZERO;
    for row in rows {
        let Some(text) = row.get_mut("text") else {
            continue;
        };
        let Some(original) = text.as_str() else {
            continue;
        };
        let started = Instant::now();
        let fixed = voisu_core::apply_single_provider_fixes(original);
        slowest = slowest.max(started.elapsed());
        seen += 1;
        if fixed != original {
            changed += 1;
            *text = Value::String(fixed);
        }
    }

    let mut stdout = io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, &run)?;
    writeln!(stdout)?;
    eprintln!(
        "# rows {seen} changed {changed} slowest {}us",
        slowest.as_micros()
    );
    Ok(())
}
