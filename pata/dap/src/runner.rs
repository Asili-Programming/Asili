//! Wires a real `RealDebugHook` up to an actual running `.as` program: compiles the file named
//! by a DAP `launch` request's `program` field and runs it on a background thread once
//! `configurationDone` fires, with a monitor thread keeping `DapSession::paused_at_line` current
//! so `stackTrace` responses reflect where execution has genuinely stopped.
//!
//! Single-file compilation only (lex → parse — no project/dependency resolution, no semantic
//! check) — matches the DAP use case of "debug this one file," not a full `pata jenga` project
//! build. A project-aware `launch` (resolving `leta` imports via `pata-core`) is a reasonable
//! future extension but out of scope for the minimum viable surface this section targets.

use asili_evaluator::debug_hook::RealDebugHook;
use asili_evaluator::ProgramOutputCapture;
use asili_lexer::tokenize;
use asili_parser::parse_tokens;
use std::sync::Arc;

use crate::server::{DapSession, ProgramOutput};

/// Build a `DapSession<RealDebugHook>` wired to actually compile and run whatever `.as` file a
/// `launch` request names, once `configurationDone` arrives — real breakpoints (from the
/// preceding `setBreakpoints` request) and the program path (from `launch`) are both passed
/// directly into the callback by `DapSession::handle` itself, so no self-referential handle back
/// into the session is needed to read them.
pub fn real_session() -> Arc<DapSession<RealDebugHook>> {
    let hook = Arc::new(RealDebugHook::new(Vec::new()));
    let hook_for_callback = Arc::clone(&hook);
    let program_thread = Arc::new(std::sync::Mutex::new(None::<std::thread::JoinHandle<()>>));
    let thread_for_callback = Arc::clone(&program_thread);

    let session = DapSession::new(Arc::clone(&hook));
    let program_output = session.program_output_handle();
    let session = session.with_on_configuration_done(move |program, breakpoint_lines| {
        let Ok(mut thread) = thread_for_callback.lock() else {
            eprintln!("pata-dap: failed to lock the debuggee thread handle");
            return;
        };
        if let Some(previous) = thread.take() {
            if previous.join().is_err() {
                eprintln!("pata-dap: previous debuggee thread panicked");
            }
        }
        hook_for_callback.reset_for_restart();
        program_output.start_run();
        *thread = launch_program(
            Arc::clone(&hook_for_callback),
            breakpoint_lines,
            program,
            Arc::clone(&program_output),
        );
    });
    Arc::new(session)
}

/// Compile `program` and run it on a new thread with `hook` attached, plus a lightweight monitor
/// thread that polls `hook.paused_at_line()` and mirrors it into `paused_at_line` (shared with
/// the owning `DapSession`) so `stackTrace` requests report the real, live paused location. Both
/// threads are fire-and-forget: `launch`/`configurationDone` in DAP is not expected to block
/// waiting for the program to finish (the client polls via `stackTrace`/`variables`/`continue`
/// instead), matching how `run()`'s own request loop keeps servicing requests concurrently with
/// the target program actually executing.
fn launch_program(
    hook: Arc<RealDebugHook>,
    breakpoint_lines: Vec<i64>,
    program: Option<String>,
    output: Arc<ProgramOutput>,
) -> Option<std::thread::JoinHandle<()>> {
    let Some(path) = program else {
        eprintln!("pata-dap: launch request did not include a program path");
        return None;
    };
    let source = match std::fs::read_to_string(&path) {
        Ok(source) => source,
        Err(error) => {
            eprintln!("pata-dap: failed to read {path}: {error}");
            return None;
        }
    };
    let tokens = match tokenize(&source) {
        Ok(tokens) => tokens,
        Err(error) => {
            eprintln!("pata-dap: failed to tokenize {path}: {error:?}");
            return None;
        }
    };
    let module = match parse_tokens(&tokens) {
        Ok(module) => module,
        Err(error) => {
            eprintln!("pata-dap: failed to parse {path}: {error:?}");
            return None;
        }
    };

    hook.set_breakpoints(breakpoint_lines.into_iter().map(|l| l as usize).collect());
    let sink = Arc::clone(&output);
    Some(std::thread::spawn(move || {
        // The program's `chapisha` output goes to the client as `output` events, not stdout,
        // which carries the protocol.
        let exit_code = {
            let _capture = ProgramOutputCapture::begin(Box::new(move |text: &str| {
                sink.push(text.to_string());
            }));
            match asili_evaluator::run_main_with_debug_hook(&module, Vec::new(), hook) {
                Ok(_) => 0,
                Err(error) => {
                    // The client sees why the program stopped, on its stderr.
                    output.push_error(error.to_string());
                    1
                }
            }
        };
        output.finish(exit_code);
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use asili_evaluator::debug_hook::DebugHook;
    use dap::prelude::*;
    use dap::requests::{
        ContinueArguments, EvaluateArguments, LaunchRequestArguments, RestartArguments,
        SetBreakpointsArguments, SetVariableArguments, StackTraceArguments,
    };
    use dap::types::SourceBreakpoint;
    use std::io::Write;
    use std::time::Duration;

    fn req(seq: i64, command: Command) -> Request {
        Request { seq, command }
    }

    /// Tests that run a real debuggee take this lock: `ProgramOutputCapture` is process-wide (a
    /// later `begin` replaces an earlier sink), so two debuggees running at once would send each
    /// other's `chapisha` output to the wrong session.
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn temp_as_file(name: &str, content: &str) -> std::path::PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("pata-dap-runner-test-{name}-{stamp}"));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("kuu.as");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(content.as_bytes()).unwrap();
        path
    }

    /// `chapisha` output of the debuggee reaches the session's capture buffer (which the DAP
    /// loop sends as `output` events), not stdout that carries the protocol.
    #[test]
    fn debuggee_output_is_captured_for_the_client() {
        let _serial = serial();
        let path = temp_as_file(
            "output",
            "kazi kuu(hoja: Orodha<Neno>) -> Tupu {\n  chapisha(\"habari\")\n}",
        );
        let session = real_session();

        let mut launch_args = LaunchRequestArguments::default();
        let mut data = serde_json::Map::new();
        data.insert(
            "program".to_string(),
            serde_json::json!(path.to_string_lossy()),
        );
        launch_args.additional_data = Some(serde_json::Value::Object(data));
        session.handle(&req(1, Command::Launch(launch_args)));
        session.handle(&req(2, Command::ConfigurationDone));

        let program_output = session.program_output_handle();
        let mut captured = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while captured.is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "debuggee printed nothing captured within 5s"
            );
            captured.extend(program_output.take().into_iter().map(|line| line.text));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(captured, vec!["habari".to_string()]);
    }

    /// End-to-end: a real `launch` naming a real `.as` file, a real breakpoint set via
    /// `setBreakpoints`, then `configurationDone` — the target program must actually start
    /// running and genuinely pause at the configured line, observable via the session's own
    /// `stackTrace`-facing state, not just the hook in isolation.
    #[test]
    fn configuration_done_launches_and_pauses_a_real_program_at_a_real_breakpoint() {
        let _serial = serial();
        let path = temp_as_file(
            "pause",
            "kazi kuu(hoja: Orodha<Neno>) -> Tupu {\n  weka a = 1\n  weka b = 2\n  weka c = 3\n}",
        );
        let session = real_session();

        let mut launch_args = LaunchRequestArguments::default();
        let mut data = serde_json::Map::new();
        data.insert(
            "program".to_string(),
            serde_json::json!(path.to_string_lossy()),
        );
        launch_args.additional_data = Some(serde_json::Value::Object(data));
        session.handle(&req(1, Command::Launch(launch_args)));

        let mut bp_args = SetBreakpointsArguments::default();
        bp_args.breakpoints = Some(vec![
            SourceBreakpoint {
                line: 3,
                ..Default::default()
            },
            SourceBreakpoint {
                line: 4,
                ..Default::default()
            },
        ]);
        session.handle(&req(2, Command::SetBreakpoints(bp_args)));

        session.handle(&req(3, Command::ConfigurationDone));

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while session.hook().paused_at_line() != Some(3) {
            assert!(
                std::time::Instant::now() < deadline,
                "breakpoint never fired within 5s"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        let generation = session.hook().pause_generation();
        let (response, _) = session.handle(&req(
            6,
            Command::Evaluate(EvaluateArguments {
                expression: "a".into(),
                ..Default::default()
            }),
        ));
        assert!(response.success);
        assert!(matches!(
            response.body,
            Some(ResponseBody::Evaluate(result)) if result.result == "Namba(1.0)"
        ));
        let (response, _) = session.handle(&req(
            7,
            Command::SetVariable(SetVariableArguments {
                variables_reference: 1,
                name: "a".into(),
                value: "9".into(),
                ..Default::default()
            }),
        ));
        assert!(response.success);
        assert_eq!(
            match response.body {
                Some(ResponseBody::SetVariable(result)) => Some(result.value),
                _ => None,
            }
            .as_deref(),
            Some("Namba(9.0)")
        );
        session.handle(&req(
            4,
            Command::Continue(ContinueArguments {
                thread_id: 1,
                single_thread: None,
            }),
        ));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while session.hook().pause_generation() <= generation {
            assert!(
                std::time::Instant::now() < deadline,
                "updated program did not stop again at the breakpoint"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            session
                .hook()
                .current_bindings()
                .into_iter()
                .find(|(name, _)| name == "a")
                .map(|(_, value)| value)
                .as_deref(),
            Some("Namba(9.0)")
        );

        let generation = session.hook().pause_generation();
        let (response, _) = session.handle(&req(
            5,
            Command::Restart(RestartArguments { arguments: None }),
        ));
        assert!(response.success);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while session.hook().pause_generation() <= generation {
            assert!(
                std::time::Instant::now() < deadline,
                "restarted program did not stop at the breakpoint"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            session
                .hook()
                .current_bindings()
                .into_iter()
                .find(|(name, _)| name == "a")
                .map(|(_, value)| value)
                .as_deref(),
            Some("Namba(1.0)")
        );
        session.hook().resume();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A breakpoint inside a called `kazi` makes `stackTrace` report the real call chain: the
    /// callee first, then the `kuu` statement that called it, with their function names and
    /// lines — not a single frame named after the entry point. `startFrame`/`levels` page it.
    /// A sawia task's calls have their own frames: a breakpoint in the function that spawned and
    /// waited for the task reports that function's own call chain, not the task's.
    #[test]
    fn stack_trace_of_a_sawia_spawner_is_not_disturbed_by_its_task() {
        let _serial = serial();
        let path = temp_as_file(
            "sawia_stack",
            "sawia kazi mtoto() -> Namba {\n  rejesha 1\n}\n\
             kazi ndani() -> Namba {\n  weka h = mtoto()\n  weka v = subiri h\n  rejesha v\n}\n\
             kazi kuu(hoja: Orodha<Neno>) -> Tupu {\n  weka r = ndani()\n}",
        );
        let session = real_session();

        let mut launch_args = LaunchRequestArguments::default();
        let mut data = serde_json::Map::new();
        data.insert(
            "program".to_string(),
            serde_json::json!(path.to_string_lossy()),
        );
        launch_args.additional_data = Some(serde_json::Value::Object(data));
        session.handle(&req(1, Command::Launch(launch_args)));

        let mut bp_args = SetBreakpointsArguments::default();
        bp_args.breakpoints = Some(vec![SourceBreakpoint {
            line: 7,
            ..Default::default()
        }]);
        session.handle(&req(2, Command::SetBreakpoints(bp_args)));
        session.handle(&req(3, Command::ConfigurationDone));

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while session.hook().paused_at_line() != Some(7) {
            assert!(
                std::time::Instant::now() < deadline,
                "breakpoint inside `ndani` never fired within 5s"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        let (response, _) = session.handle(&req(
            4,
            Command::StackTrace(StackTraceArguments {
                thread_id: 1,
                start_frame: None,
                levels: None,
                format: None,
            }),
        ));
        let Some(ResponseBody::StackTrace(body)) = response.body else {
            panic!("expected StackTrace body")
        };
        let frames: Vec<(&str, i64)> = body
            .stack_frames
            .iter()
            .map(|frame| (frame.name.as_str(), frame.line))
            .collect();
        assert_eq!(frames, vec![("ndani", 7), ("kuu", 10)]);
    }

    #[test]
    fn stack_trace_reports_the_caller_chain_with_real_function_names() {
        let _serial = serial();
        let path = temp_as_file(
            "stack",
            "kazi ndani(x: Namba) -> Namba {\n  weka y = x + 1\n  rejesha y\n}\n\
             kazi kuu(hoja: Orodha<Neno>) -> Tupu {\n  weka a = ndani(1)\n  weka b = 2\n}",
        );
        let session = real_session();

        let mut launch_args = LaunchRequestArguments::default();
        let mut data = serde_json::Map::new();
        data.insert(
            "program".to_string(),
            serde_json::json!(path.to_string_lossy()),
        );
        launch_args.additional_data = Some(serde_json::Value::Object(data));
        session.handle(&req(1, Command::Launch(launch_args)));

        let mut bp_args = SetBreakpointsArguments::default();
        bp_args.breakpoints = Some(vec![SourceBreakpoint {
            line: 2,
            ..Default::default()
        }]);
        session.handle(&req(2, Command::SetBreakpoints(bp_args)));
        session.handle(&req(3, Command::ConfigurationDone));

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while session.hook().paused_at_line() != Some(2) {
            assert!(
                std::time::Instant::now() < deadline,
                "breakpoint inside `ndani` never fired within 5s"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        let stack_trace = |seq: i64, start_frame: Option<i64>, levels: Option<i64>| {
            let (response, _) = session.handle(&req(
                seq,
                Command::StackTrace(StackTraceArguments {
                    thread_id: 1,
                    start_frame,
                    levels,
                    format: None,
                }),
            ));
            assert!(response.success);
            let Some(ResponseBody::StackTrace(body)) = response.body else {
                panic!("expected StackTrace body")
            };
            body
        };

        let body = stack_trace(4, None, None);
        assert_eq!(body.total_frames, Some(2));
        let frames: Vec<(&str, i64)> = body
            .stack_frames
            .iter()
            .map(|frame| (frame.name.as_str(), frame.line))
            .collect();
        assert_eq!(frames, vec![("ndani", 2), ("kuu", 6)]);
        assert!(body.stack_frames.iter().all(|frame| frame
            .source
            .as_ref()
            .and_then(|s| s.path.as_deref())
            == Some(path.to_string_lossy().as_ref())));

        let page = stack_trace(5, Some(1), Some(1));
        assert_eq!(page.total_frames, Some(2));
        assert_eq!(page.stack_frames.len(), 1);
        assert_eq!(page.stack_frames[0].name, "kuu");
        assert_eq!(page.stack_frames[0].line, 6);

        session.handle(&req(
            6,
            Command::Continue(ContinueArguments {
                thread_id: 1,
                single_thread: None,
            }),
        ));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
