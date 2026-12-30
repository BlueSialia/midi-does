use std::collections::HashMap;
use std::io::Read;
use std::process::Command as ShellCommand;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::app::resolve_shell;
use crate::config::{
    CmpOp, Comparison, DEFAULT_CUSTOM_INTERVAL_MS, MIN_BLINK_INTERVAL_MS, MIN_CUSTOM_INTERVAL_MS,
    OutputKind, Source,
};
use crate::pipewire::PwObject;

use super::{
    FeedbackResult, MCU_LED_RING_CMD, MCU_SCRIBBLE_STRIP_CMD, MCU_SYSEX_HEADER, SYSEX_TERMINATOR,
    find_pw_object, route_is_active_with_edges,
};

const VOLUME_EQ_EPSILON: f64 = 0.001;
const CUSTOM_SOURCE_TIMEOUT: Duration = Duration::from_secs(1);
/// Default minimum time a `Source::Custom` result is reused without re-spawning a shell.
pub(super) const DEFAULT_CUSTOM_CACHE_TTL: Duration =
    Duration::from_millis(DEFAULT_CUSTOM_INTERVAL_MS);
/// Cap on captured stdout from a `Source::Custom` command so a runaway
/// command cannot exhaust memory before it is killed.
const MAX_CUSTOM_OUTPUT_BYTES: u64 = 64 * 1024;

pub(super) struct EvalContext<'a> {
    pub(super) pw_objects: &'a [PwObject],
    pub(super) layer_name: &'a str,
    pub(super) bank_offset: u8,
    pub(super) raw_midi_values: &'a HashMap<String, u8>,
    pub(super) pw_link_edges: &'a [(String, String)],
    pub(super) published_at: std::time::SystemTime,
}

fn is_true(text: &str) -> bool {
    text == "true" || text == "1"
}

fn as_normalized(text: &str) -> f64 {
    text.parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
        .clamp(0.0, 1.0)
}

pub(super) fn visual_value(text: &str) -> f64 {
    if is_true(text) {
        1.0
    } else {
        as_normalized(text)
    }
}

pub(super) fn interpret_feedback(kind: OutputKind, line1: &str, line2: &str) -> FeedbackResult {
    match kind {
        OutputKind::Led => FeedbackResult::Led(is_true(line1)),
        OutputKind::LedRing | OutputKind::LedRingCc => {
            FeedbackResult::LedRing(as_normalized(line1))
        }
        OutputKind::Scribble => FeedbackResult::Scribble(line1.to_string(), line2.to_string()),
    }
}

fn kill_process_group(pid: u32) {
    unsafe {
        libc::killpg(pid as libc::pid_t, libc::SIGKILL);
    }
}

fn run_custom_with_timeout(cmd: &str, timeout: Duration, shell: Option<&str>) -> String {
    use std::os::unix::process::CommandExt;

    let mut child = match ShellCommand::new(resolve_shell(shell))
        .arg("-c")
        .arg(cmd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            log::warn!("Source::Custom spawn failed: {e}");
            return String::new();
        }
    };

    let Some(mut stdout) = child.stdout.take() else {
        log::warn!("Source::Custom: child stdout unavailable");
        kill_process_group(child.id());
        let _ = child.wait();
        return String::new();
    };

    let output = Arc::new(Mutex::new(Vec::<u8>::new()));
    let output_shared = Arc::clone(&output);
    // SIGKILL on the process group closes stdout for ordinary children, but a
    // grandchild that escaped the group with `setsid` can keep the pipe's write
    // end open indefinitely. A non-blocking reader with its own deadline keeps
    // `join()` bounded even in that case.
    let reader_deadline = Instant::now() + timeout + Duration::from_millis(1500);
    let reader = std::thread::spawn(move || {
        use std::os::unix::io::AsRawFd;

        let fd = stdout.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags >= 0 {
            unsafe {
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }

        let cap = MAX_CUSTOM_OUTPUT_BYTES as usize;
        let mut captured = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let take = n.min(cap.saturating_sub(captured.len()));
                    if take > 0 {
                        captured.extend_from_slice(&buf[..take]);
                    }
                    if captured.len() >= cap {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= reader_deadline {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        if let Ok(mut guard) = output_shared.lock() {
            *guard = captured;
        }
    });

    let deadline = Instant::now() + timeout;
    let mut exited = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                exited = true;
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break,
        }
    }

    // Always kill the whole process group before joining the reader. After a
    // timeout this terminates a runaway command; after a normal exit it reaps
    // any grandchild that inherited stdout, so the reader reaches EOF instead
    // of blocking forever.
    kill_process_group(child.id());
    let _ = child.wait();

    if reader.join().is_err() {
        log::warn!("Source::Custom output reader panicked");
        return String::new();
    }
    if !exited {
        return String::new();
    }
    let bytes = match output.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    String::from_utf8_lossy(bytes.as_slice()).trim().to_string()
}

struct CachedCustom {
    value: String,
    recorded_at: Instant,
}

/// Per-custom-worker result cache with a time-to-live. Because a custom
/// command's output depends only on time/external state between runs (not on
/// which icon asked for it), caching by command string also deduplicates
/// identical commands used by several entries in the same pass.
#[derive(Default)]
pub(super) struct CustomCache {
    entries: HashMap<(String, String), CachedCustom>,
}

impl CustomCache {
    fn get_or_run(&mut self, cmd: &str, ttl: Duration, shell: Option<&str>) -> String {
        // Key by resolved shell as well as command so the same script run under
        // two different shells never reuses the other shell's cached output.
        let key = (resolve_shell(shell), cmd.to_string());
        if let Some(entry) = self.entries.get(&key)
            && entry.recorded_at.elapsed() < ttl
        {
            return entry.value.clone();
        }
        let value = run_custom_with_timeout(cmd, CUSTOM_SOURCE_TIMEOUT, shell);
        self.entries.insert(
            key,
            CachedCustom {
                value: value.clone(),
                recorded_at: Instant::now(),
            },
        );
        value
    }
}

fn custom_ttl(interval_ms: Option<u64>) -> Duration {
    interval_ms
        .map(|ms| Duration::from_millis(ms.max(MIN_CUSTOM_INTERVAL_MS)))
        .unwrap_or(DEFAULT_CUSTOM_CACHE_TTL)
}

#[cfg(test)]
pub(super) fn evaluate_source_with_context(source: &Source, context: &EvalContext<'_>) -> String {
    let mut cache = CustomCache::default();
    eval_source(source, context, &mut cache)
}

pub(super) fn evaluate_source_with_cache(
    source: &Source,
    context: &EvalContext<'_>,
    cache: &mut CustomCache,
) -> String {
    eval_source(source, context, cache)
}

fn eval_source(source: &Source, context: &EvalContext<'_>, cache: &mut CustomCache) -> String {
    match source {
        Source::Direct { value } => value.clone(),
        Source::HardwareInput { input_label } => {
            let raw = context
                .raw_midi_values
                .get(input_label)
                .copied()
                .unwrap_or(0) as f64;
            format!("{:.4}", raw / 127.0)
        }
        Source::Volume { target } => find_pw_object(context.pw_objects, target)
            .and_then(|o| o.volume)
            .map(|v| format!("{:.4}", v))
            .unwrap_or_else(|| "0.0".to_string()),
        Source::Muted { target } => {
            let muted = find_pw_object(context.pw_objects, target).is_some_and(|o| o.muted);
            (if muted { "true" } else { "false" }).to_string()
        }
        Source::RouteActive { stream, sink } => {
            let active =
                route_is_active_with_edges(context.pw_link_edges, context.pw_objects, stream, sink);
            (if active { "true" } else { "false" }).to_string()
        }
        Source::LayerActive { layer } => (if layer == context.layer_name {
            "true"
        } else {
            "false"
        })
        .to_string(),
        Source::Bank => context.bank_offset.to_string(),
        Source::Custom {
            cmd,
            interval_ms,
            shell,
        } => cache.get_or_run(cmd, custom_ttl(*interval_ms), shell.as_deref()),
        Source::If {
            condition,
            then_source,
            else_source,
        } => {
            let cond_true = eval_comparison(condition, context, cache);
            if cond_true {
                eval_source(then_source, context, cache)
            } else {
                eval_source(else_source, context, cache)
            }
        }
        Source::RingRange { source, min, max } => {
            let inner = eval_source(source, context, cache);
            let val: f64 = inner
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .unwrap_or(0.0);
            let range = max.saturating_sub(*min) as f64;
            let mapped = *min as f64 + val * range;
            format!("{:.4}", mapped / 127.0)
        }
        Source::Blink { a, b, interval_ms } => {
            let interval_ms = (*interval_ms).max(MIN_BLINK_INTERVAL_MS);
            let period = interval_ms.saturating_mul(2).max(1);
            let phase = context
                .published_at
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64
                % period;
            if phase < interval_ms {
                eval_source(a, context, cache)
            } else {
                eval_source(b, context, cache)
            }
        }
    }
}

#[cfg(test)]
pub(super) fn evaluate_comparison_with_context(
    comparison: &Comparison,
    context: &EvalContext<'_>,
) -> bool {
    eval_comparison(comparison, context, &mut CustomCache::default())
}

fn eval_comparison(
    comparison: &Comparison,
    context: &EvalContext<'_>,
    cache: &mut CustomCache,
) -> bool {
    let left = eval_source(&comparison.left, context, cache);
    let right = eval_source(&comparison.right, context, cache);

    if let (Ok(la), Ok(ra)) = (left.parse::<f64>(), right.parse::<f64>()) {
        match comparison.op {
            CmpOp::Lt => la < ra,
            CmpOp::Lte => la <= ra,
            CmpOp::Gt => la > ra,
            CmpOp::Gte => la >= ra,
            CmpOp::Eq => (la - ra).abs() < VOLUME_EQ_EPSILON,
        }
    } else {
        match comparison.op {
            CmpOp::Lt => left < right,
            CmpOp::Lte => left <= right,
            CmpOp::Gt => left > right,
            CmpOp::Gte => left >= right,
            CmpOp::Eq => left == right,
        }
    }
}

/// Build an MCU LED ring SysEx message (Single mode): header, command, ring
pub(super) fn ring_value(normalized: f64) -> u8 {
    (normalized.clamp(0.0, 1.0) * 127.0).round() as u8
}

/// Build an MCU LED ring SysEx message (Single mode): header, command, ring
/// index, mode, value, and terminator.
pub(super) fn build_led_ring_sysex(normalized: f64, ring: u8) -> Vec<u8> {
    let mut data = MCU_SYSEX_HEADER.to_vec();
    data.extend_from_slice(&[
        MCU_LED_RING_CMD,
        ring & 0x07,
        0x00, // Single mode
        ring_value(normalized),
        SYSEX_TERMINATOR,
    ]);
    data
}

/// Build an MCU scribble strip SysEx message: header, command, two padded
/// 7-character lines, and the terminator.
pub(super) fn build_scribble_sysex(line1: &str, line2: &str, strip: u8) -> Vec<u8> {
    let mut data: Vec<u8> = MCU_SYSEX_HEADER
        .iter()
        .copied()
        .chain([MCU_SCRIBBLE_STRIP_CMD, strip & 0x07])
        .collect();
    for line in [line1, line2] {
        let sanitized: String = line
            .chars()
            .take(7)
            .map(|c| if (' '..='~').contains(&c) { c } else { ' ' })
            .collect();
        data.extend(format!("{:<7}", sanitized).bytes());
    }
    data.push(SYSEX_TERMINATOR);
    data
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Source;
    use std::collections::HashMap;

    fn eval_context<'a>(
        raw_midi_values: &'a HashMap<String, u8>,
        published_at: std::time::SystemTime,
    ) -> EvalContext<'a> {
        EvalContext {
            pw_objects: &[],
            layer_name: "A",
            bank_offset: 0,
            raw_midi_values,
            pw_link_edges: &[],
            published_at,
        }
    }

    /// #feature MCU-SCRIB — only printable ASCII is kept; control characters,
    /// DEL, and non-ASCII characters become single-byte spaces.
    #[test]
    fn test_build_scribble_sysex_sanitizes_non_printable() {
        let data = build_scribble_sysex("a\nb\tc\x1b\x7f", "caf\u{00e9}", 0);
        assert_eq!(data.len(), 22);
        assert_eq!(&data[7..14], b"a b c  ");
        assert_eq!(&data[14..21], b"caf    ");

        let data2 = build_scribble_sysex("\0\0\0\0\0\0\0", "12345678", 0);
        assert_eq!(data2.len(), 22);
        assert_eq!(&data2[7..14], b"       ");
        assert_eq!(&data2[14..21], b"1234567");
    }

    /// #feature FB-RING — non-finite feedback values normalize to 0.0 so cache
    /// equality stays stable and hardware never receives NaN or infinity.
    #[test]
    fn test_non_finite_feedback_normalized_to_zero() {
        for text in ["NaN", "nan", "inf", "-inf", "1e999"] {
            assert!(
                matches!(
                    interpret_feedback(OutputKind::LedRing, text, ""),
                    FeedbackResult::LedRing(v) if v == 0.0
                ),
                "expected LedRing(0.0) for {text:?}"
            );
            assert_eq!(visual_value(text), 0.0, "expected 0.0 visual for {text:?}");
        }
    }

    /// #feature FB-RING — RingRange parses non-finite inner values as 0.0
    /// instead of propagating NaN into the mapped output.
    #[test]
    fn test_ring_range_non_finite_inner() {
        let raw = HashMap::new();
        let context = eval_context(&raw, std::time::SystemTime::UNIX_EPOCH);
        for value in ["NaN", "inf", "-inf"] {
            let source = Source::RingRange {
                source: Box::new(Source::Direct {
                    value: value.into(),
                }),
                min: 10,
                max: 20,
            };
            let result = evaluate_source_with_context(&source, &context);
            assert_eq!(result, "0.0787", "unexpected result for {value:?}");
        }
    }

    /// #feature FB-RING — Blink with u64::MAX interval must not overflow when
    /// computing the two-phase period.
    #[test]
    fn test_blink_huge_interval_does_not_overflow() {
        let source = Source::Blink {
            a: Box::new(Source::Direct {
                value: "true".into(),
            }),
            b: Box::new(Source::Direct {
                value: "false".into(),
            }),
            interval_ms: u64::MAX,
        };
        let raw = HashMap::new();
        let context = eval_context(&raw, std::time::SystemTime::UNIX_EPOCH);
        assert_eq!(evaluate_source_with_context(&source, &context), "true");
    }

    /// #feature FB-CUSTOM — stdout from a custom command is captured and trimmed.
    #[test]
    fn test_run_custom_captures_stdout() {
        let out = run_custom_with_timeout("printf 'hello\\n'", Duration::from_secs(2), None);
        assert_eq!(out, "hello");
    }

    /// #feature FB-CUSTOM — a timed-out command is killed with its process
    /// group and yields no output.
    #[test]
    fn test_run_custom_timeout_kills_process_group() {
        let start = Instant::now();
        let out = run_custom_with_timeout("sleep 30", Duration::from_millis(100), None);
        assert_eq!(out, "");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "timed-out custom command blocked for {:?}",
            start.elapsed()
        );
    }

    /// #feature FB-CUSTOM — a grandchild that escapes the process group with
    /// `setsid` and keeps stdout open must not make the reader join hang.
    #[test]
    fn test_run_custom_escaped_grandchild_does_not_hang() {
        let start = Instant::now();
        let out = run_custom_with_timeout(
            "setsid sh -c 'sleep 10' & sleep 30",
            Duration::from_millis(100),
            None,
        );
        assert_eq!(out, "");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "escaped grandchild blocked custom command for {:?}",
            start.elapsed()
        );
    }

    #[test]
    // #feature FB-CUSTOM
    fn custom_cache_reuses_value_within_ttl_without_respawning() {
        let dir = tempfile::tempdir().unwrap();
        let counter_path = dir.path().join("runs.txt");
        let cmd = format!("echo x >> {}; echo done", counter_path.display());
        let source = Source::Custom {
            cmd: cmd.clone(),
            interval_ms: Some(60_000),
            shell: Some("sh".into()),
        };
        let raw_values = HashMap::new();
        let context = EvalContext {
            pw_objects: &[],
            layer_name: "",
            bank_offset: 0,
            raw_midi_values: &raw_values,
            pw_link_edges: &[],
            published_at: std::time::SystemTime::now(),
        };
        let mut cache = CustomCache::default();

        assert_eq!(
            evaluate_source_with_cache(&source, &context, &mut cache),
            "done"
        );
        assert_eq!(
            evaluate_source_with_cache(&source, &context, &mut cache),
            "done"
        );
        let runs = std::fs::read_to_string(&counter_path).unwrap();
        assert_eq!(
            runs.lines().count(),
            1,
            "cached TTL must prevent second shell run"
        );

        // Uncached evaluation runs the shell again (proves counter is live).
        let uncached = Source::Custom {
            cmd: cmd.clone(),
            interval_ms: None,
            shell: None,
        };
        assert_eq!(evaluate_source_with_context(&uncached, &context), "done");
        let runs2 = std::fs::read_to_string(&counter_path).unwrap();
        assert_eq!(runs2.lines().count(), 2);

        // Same command under a DIFFERENT shell string must not reuse cache.
        let other_shell = Source::Custom {
            cmd,
            interval_ms: Some(60_000),
            shell: Some("/bin/sh".into()),
        };
        assert_eq!(
            evaluate_source_with_cache(&other_shell, &context, &mut cache),
            "done"
        );
        let runs3 = std::fs::read_to_string(&counter_path).unwrap();
        assert_eq!(
            runs3.lines().count(),
            3,
            "different shell override must miss cache of first shell"
        );
    }

    #[test]
    fn custom_interval_minimum_is_enforced() {
        assert_eq!(
            custom_ttl(Some(0)),
            Duration::from_millis(MIN_CUSTOM_INTERVAL_MS)
        );
        assert_eq!(
            custom_ttl(Some(1)),
            Duration::from_millis(MIN_CUSTOM_INTERVAL_MS)
        );
        assert_eq!(
            custom_ttl(Some(MIN_CUSTOM_INTERVAL_MS)),
            Duration::from_millis(MIN_CUSTOM_INTERVAL_MS)
        );
        assert_eq!(custom_ttl(None), DEFAULT_CUSTOM_CACHE_TTL);
    }

    #[test]
    fn run_custom_honors_explicit_shell_binary() {
        let ok = run_custom_with_timeout("printf 'posix'", Duration::from_secs(2), Some("sh"));
        assert_eq!(ok, "posix");
        // Nonexistent shell override cannot execute and returns empty.
        let missing = run_custom_with_timeout(
            "printf 'posix'",
            Duration::from_millis(200),
            Some("/nonexistent/shell-binary-for-test"),
        );
        assert_eq!(missing, "");
    }
}
