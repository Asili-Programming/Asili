//! I/O shim so builtins (matumizi, faili, ...) don't have to repeat target-detection logic.
//!
//! Three cases:
//! - Not wasm32: std's `println!`/`eprintln!`/stdin/fs.
//! - wasm32 with the `wasm-browser` feature: route stdout/stderr to `console.log`/
//!   `console.error` via wasm-bindgen, and load native code through the page
//!   (`load_native_module`). There is no stdin or real filesystem in a browser, so `read_stdin`
//!   and file ops report an explicit error rather than silently no-op.
//! - wasm32 without it: a silent no-op default, so an unconfigured `wasm32-unknown-unknown`
//!   build still compiles (it cannot load native code, so it cannot run programs).

// Runtime code never panics on its own: an impossible state is an error the program sees
// (and its safe state handles), not a crash (see docs/design/safety-critical-roadmap.md §3).
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::todo,
        clippy::unimplemented
    )
)]

use crate::value::EvalError;

/// Block-buffered program output. `println!` flushes on every newline even into a pipe or a
/// file — one `write` system call per `chapisha`. While a [`BlockOutput`] guard is alive and
/// stdout is not a terminal, output collects here instead and goes out in large writes (as C's
/// stdio does); it is flushed before reading input, before writing to stderr (so the two stay in
/// order when they share a file), before `toka`, and when the guard drops.
#[cfg(not(target_arch = "wasm32"))]
mod out {
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, Ordering};

    static BLOCK: AtomicBool = AtomicBool::new(false);
    static STDERR_PROGRAM_OUTPUT: AtomicBool = AtomicBool::new(false);
    static CAPTURING: AtomicBool = AtomicBool::new(false);
    static NEXT_CAPTURE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    /// Active captures, innermost last: the last one receives the output.
    static CAPTURE: parking_lot::Mutex<Vec<(u64, Box<dyn Fn(&str) + Send>)>> =
        parking_lot::Mutex::new(Vec::new());
    static BUF: parking_lot::Mutex<Vec<u8>> = parking_lot::Mutex::new(Vec::new());
    const LIMIT: usize = 32 * 1024;

    pub fn write_line(s: &str) {
        if CAPTURING.load(Ordering::Relaxed) {
            if let Some((_, sink)) = CAPTURE.lock().last() {
                sink(s);
                return;
            }
        }
        if STDERR_PROGRAM_OUTPUT.load(Ordering::Relaxed) {
            eprintln!("{s}");
            return;
        }
        if !BLOCK.load(Ordering::Relaxed) {
            println!("{s}");
            return;
        }
        let mut buf = BUF.lock();
        buf.extend_from_slice(s.as_bytes());
        buf.push(b'\n');
        if buf.len() >= LIMIT {
            drain(&mut buf);
        }
    }

    fn drain(buf: &mut Vec<u8>) {
        if !buf.is_empty() {
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(buf);
            let _ = out.flush();
            buf.clear();
        }
    }

    pub fn flush() {
        drain(&mut BUF.lock());
    }

    /// Buffer program output until dropped (a no-op when stdout is a terminal, where each line
    /// should appear as it is written).
    pub struct BlockOutput(bool);

    /// Route program `chapisha` output to stderr while a CLI command emits machine-readable
    /// JSON on stdout.
    pub struct ProgramOutputToStderr(bool);

    impl ProgramOutputToStderr {
        pub fn begin() -> Self {
            Self(STDERR_PROGRAM_OUTPUT.swap(true, Ordering::SeqCst))
        }
    }

    impl Drop for ProgramOutputToStderr {
        fn drop(&mut self) {
            STDERR_PROGRAM_OUTPUT.store(self.0, Ordering::SeqCst);
        }
    }

    /// Hand program `chapisha` output to `sink` (one call per line, without the newline) instead
    /// of stdout, until dropped. A debugger uses it so the debuggee's output cannot corrupt its
    /// own protocol stream. Captures nest: a later `begin` takes the output until its guard
    /// drops, then the earlier capture takes it back. A guard removes only its own capture.
    pub struct ProgramOutputCapture(u64);

    impl ProgramOutputCapture {
        pub fn begin(sink: Box<dyn Fn(&str) + Send>) -> Self {
            let id = NEXT_CAPTURE.fetch_add(1, Ordering::SeqCst);
            let mut captures = CAPTURE.lock();
            captures.push((id, sink));
            CAPTURING.store(true, Ordering::SeqCst);
            Self(id)
        }
    }

    impl Drop for ProgramOutputCapture {
        fn drop(&mut self) {
            let mut captures = CAPTURE.lock();
            captures.retain(|(id, _)| *id != self.0);
            CAPTURING.store(!captures.is_empty(), Ordering::SeqCst);
        }
    }

    impl BlockOutput {
        pub fn begin() -> Self {
            let block = !std::io::IsTerminal::is_terminal(&std::io::stdout());
            if block {
                // A panic (an interpreter bug; `panic = "abort"` in release builds skips this
                // guard's drop) must not swallow what the program already printed.
                static HOOK: std::sync::Once = std::sync::Once::new();
                HOOK.call_once(|| {
                    let previous = std::panic::take_hook();
                    std::panic::set_hook(Box::new(move |info| {
                        if let Some(mut buf) = BUF.try_lock() {
                            drain(&mut buf);
                        }
                        previous(info);
                    }));
                });
                BLOCK.store(true, Ordering::Relaxed);
            }
            BlockOutput(block)
        }
    }

    impl Drop for BlockOutput {
        fn drop(&mut self) {
            if self.0 {
                BLOCK.store(false, Ordering::Relaxed);
                flush();
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use out::{flush as flush_stdout, BlockOutput, ProgramOutputCapture, ProgramOutputToStderr};

/// Nothing is buffered without std I/O.
#[cfg(target_arch = "wasm32")]
pub fn flush_stdout() {}

#[cfg(not(target_arch = "wasm32"))]
pub fn write_stdout(s: &str) {
    out::write_line(s);
}

#[cfg(not(target_arch = "wasm32"))]
pub fn write_stderr(s: &str) {
    out::flush();
    eprintln!("{s}");
}

#[cfg(not(target_arch = "wasm32"))]
pub fn read_stdin() -> Result<String, EvalError> {
    // A prompt written just before must be visible while waiting for the answer.
    out::flush();
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(_) => {
            if line.ends_with('\n') {
                line.pop();
            }
            if line.ends_with('\r') {
                line.pop();
            }
            Ok(line)
        }
        Err(e) => Err(EvalError::Panic(format!("omba: hitilafu ya kusoma: {e}"))),
    }
}

#[cfg(all(target_arch = "wasm32", feature = "wasm-browser"))]
mod browser {
    use wasm_bindgen::prelude::*;

    #[wasm_bindgen]
    extern "C" {
        #[wasm_bindgen(js_namespace = console, js_name = log)]
        pub fn log(s: &str);
        #[wasm_bindgen(js_namespace = console, js_name = error)]
        pub fn error(s: &str);
        /// The page's loader for native code (`asili_nguvu_load` on `globalThis`): instantiate
        /// `bytes` with `env.memory`, `env.table` and `env.base` (where the table grew by
        /// `count`), and return that base. See `load_native_module`.
        #[wasm_bindgen(catch, js_name = asili_nguvu_load)]
        pub fn nguvu_load(
            bytes: &[u8],
            count: u32,
            memory: JsValue,
            table: JsValue,
        ) -> Result<u32, JsValue>;
    }
}

#[cfg(all(target_arch = "wasm32", feature = "wasm-browser"))]
pub fn write_stdout(s: &str) {
    browser::log(s);
}

#[cfg(all(target_arch = "wasm32", feature = "wasm-browser"))]
pub fn write_stderr(s: &str) {
    browser::error(s);
}

#[cfg(all(target_arch = "wasm32", feature = "wasm-browser"))]
pub fn read_stdin() -> Result<String, EvalError> {
    Err(EvalError::Panic(
        "omba: stdin haipatikani kwenye kivinjari".to_string(),
    ))
}

#[cfg(all(target_arch = "wasm32", not(feature = "wasm-browser")))]
pub fn write_stdout(_s: &str) {}

#[cfg(all(target_arch = "wasm32", not(feature = "wasm-browser")))]
pub fn write_stderr(_s: &str) {}

/// Instantiate a wasm module of native code beside this one (sharing its memory and function
/// table) whose `count` functions fill the table from the index returned (see `nguvu::wasm`).
#[cfg(all(target_arch = "wasm32", feature = "wasm-browser"))]
pub fn load_native_module(bytes: &[u8], count: u32) -> Result<usize, String> {
    let memory = wasm_bindgen::memory();
    let table = wasm_bindgen::function_table();
    browser::nguvu_load(bytes, count, memory, table)
        .map(|base| base as usize)
        .map_err(|e| format!("msimbo asilia haukupakiwa: {e:?}"))
}

#[cfg(all(target_arch = "wasm32", not(feature = "wasm-browser")))]
pub fn read_stdin() -> Result<String, EvalError> {
    Err(EvalError::Panic(
        "omba: stdin haipatikani kwenye WASM".to_string(),
    ))
}

/// Tag that opens a virtual-board event on the console channel (see `ubao`). Program output
/// never starts with the control character, so the page can tell the two apart.
#[cfg(all(target_arch = "wasm32", feature = "wasm-browser"))]
pub const EVENT_TAG: &str = "\u{1}ASILI-EVT ";

/// Send one virtual-board event (a JSON object) to the page. Native builds keep their events in
/// memory only (`ubao::tukio`), so this does nothing there.
#[cfg(all(target_arch = "wasm32", feature = "wasm-browser"))]
pub fn write_event(json: &str) {
    browser::log(&format!("{EVENT_TAG}{json}"));
}

#[cfg(not(all(target_arch = "wasm32", feature = "wasm-browser")))]
pub fn write_event(_json: &str) {}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod capture_tests {
    use super::{write_stdout, ProgramOutputCapture};
    use std::sync::{Arc, Mutex};

    fn sink() -> (Arc<Mutex<Vec<String>>>, Box<dyn Fn(&str) + Send>) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let into = Arc::clone(&lines);
        (
            lines,
            Box::new(move |s: &str| into.lock().unwrap().push(s.to_string())),
        )
    }

    /// A finished inner capture gives the output back to the outer one, and never takes the
    /// outer one's sink down with it.
    #[test]
    fn a_finished_capture_hands_output_back_to_the_one_under_it() {
        let (outer, outer_sink) = sink();
        let (inner, inner_sink) = sink();
        let outer_guard = ProgramOutputCapture::begin(outer_sink);
        write_stdout("one");
        {
            let _inner_guard = ProgramOutputCapture::begin(inner_sink);
            write_stdout("two");
        }
        write_stdout("three");
        drop(outer_guard);
        assert_eq!(*outer.lock().unwrap(), vec!["one", "three"]);
        assert_eq!(*inner.lock().unwrap(), vec!["two"]);
    }
}
