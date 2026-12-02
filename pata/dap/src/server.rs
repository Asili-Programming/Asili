//! `pata-dap`'s request/response handling: minimum viable DAP surface per
//! `docs/design/pata-implementation-spec.md` Section 20 — `initialize`, `launch`,
//! `setBreakpoints`, `configurationDone`, `continue`, `stackTrace`, `scopes`, `variables`,
//! `threads`, `disconnect`. Not the full DAP spec (no `stepIn`/`stepOut`/watch
//! expressions/conditional breakpoints in this pass) — enough to single-step through a running
//! `.as` program via breakpoints and inspect variables once `core/evaluator` implements
//! `DebugHook` for real.
//!
//! Structurally mirrors `pata-lsp/src/server.rs`'s shape (a `Backend`-equivalent struct holding
//! shared state, a request/response loop) even though DAP and LSP are different protocols with
//! different message shapes — same overall "hold state, dispatch on message type" pattern.
//!
//! Session state note: `DapSession` tracks breakpoint lines and the last-known paused line
//! itself (`breakpoint_lines`/`paused_at_line`), rather than through `DebugHook` — the contract's
//! own 3-method shape (`should_pause`/`resume`/`current_bindings`) has no "configure breakpoints"
//! or "what line are you at" method, since that's an intentionally minimal surface for whoever
//! implements it in `core/evaluator` later. A real hook implementation will need its own way to
//! learn which lines are breakpoints (e.g. a constructor parameter, not a trait method) — this
//! module's `breakpoint_lines` is `pata-dap`'s own bookkeeping for building correct
//! `SetBreakpoints`/`StackTrace` responses, independent of however a real hook tracks the same
//! information on the evaluator side.

use dap::events::{ContinuedEventBody, Event, ExitedEventBody, OutputEventBody, StoppedEventBody};
use dap::prelude::*;
use dap::types::{
    Breakpoint, Capabilities, OutputEventCategory, Scope, Source, StackFrame, StoppedEventReason,
    Thread, Variable,
};
use std::io::{BufReader, BufWriter, Read, Write};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

use asili_evaluator::debug_hook::{DebugHook, DebugPauseReason};

/// Program output captured while the debuggee runs. The debuggee's thread pushes lines; the
/// monitor thread in `run_session` drains them as DAP `output` events, so they never share
/// stdout with the protocol stream.
/// One line the debuggee produced: printed (`chapisha`), or an error that stopped it.
pub struct ProgramLine {
    pub stderr: bool,
    pub text: String,
}

/// What the debuggee produces on its own thread, and how its run ended, for the server loop to
/// send to the client.
#[derive(Default)]
pub struct ProgramOutput {
    lines: std::sync::Mutex<Vec<ProgramLine>>,
    /// The run's thread has ended (see `finish`).
    finished: AtomicBool,
    exit_code: std::sync::atomic::AtomicI64,
    /// The run's `terminated` event has been claimed (see `claim_terminated`).
    terminated: AtomicBool,
}

impl ProgramOutput {
    pub fn push(&self, text: String) {
        self.add(false, text);
    }

    /// An error that stopped the run, reported on the client's stderr.
    pub fn push_error(&self, text: String) {
        self.add(true, text);
    }

    fn add(&self, stderr: bool, text: String) {
        if let Ok(mut lines) = self.lines.lock() {
            lines.push(ProgramLine { stderr, text });
        }
    }

    /// Remove and return every line captured so far, in the order it was produced.
    pub fn take(&self) -> Vec<ProgramLine> {
        self.lines
            .lock()
            .map(|mut lines| std::mem::take(&mut *lines))
            .unwrap_or_default()
    }

    /// A new run is starting: it has not ended and has no `terminated` event yet.
    pub fn start_run(&self) {
        self.finished.store(false, Ordering::SeqCst);
        self.terminated.store(false, Ordering::SeqCst);
    }

    /// The run's thread has ended with `exit_code`. Called after all its output is pushed.
    pub fn finish(&self, exit_code: i64) {
        self.exit_code.store(exit_code, Ordering::SeqCst);
        self.finished.store(true, Ordering::SeqCst);
    }

    /// The exit code, once the run has ended.
    pub fn exit_code(&self) -> Option<i64> {
        if self.finished.load(Ordering::SeqCst) {
            Some(self.exit_code.load(Ordering::SeqCst))
        } else {
            None
        }
    }

    /// Claim the run's one `terminated` event: true for the first claim only.
    pub fn claim_terminated(&self) -> bool {
        !self.terminated.swap(true, Ordering::SeqCst)
    }
}

pub struct DapSession<H: DebugHook> {
    hook: Arc<H>,
    /// Output the debuggee prints, shared with its thread (see `ProgramOutput`).
    program_output: Arc<ProgramOutput>,
    breakpoint_lines: std::sync::Mutex<Vec<i64>>,
    source_path: std::sync::Mutex<Option<String>>,
    /// The line last reported as paused-at, for `stackTrace` responses. `Arc`-wrapped so a
    /// background monitor thread (spawned by `on_configuration_done`'s callback, when set, to
    /// watch a real running program) can update it without needing the whole session behind an
    /// `Arc` — `0` before any pause has occurred.
    paused_at_line: Arc<std::sync::atomic::AtomicI64>,
    /// Called once when the DAP client signals `configurationDone` (breakpoints are set, ready
    /// to run), given the `program` path from the preceding `launch` request and the breakpoint
    /// lines from the preceding `setBreakpoints` request (both already known to `handle()` at
    /// the call site, so passed directly rather than the callback needing its own handle back
    /// into `self`) — `None` for a session with nothing real to launch (every existing test
    /// against `MockHook`), `Some` for a real session (see `crate::runner::real_session`), which
    /// compiles and starts running the target program on a background thread.
    on_configuration_done: Option<Box<dyn Fn(Option<String>, Vec<i64>) + Send + Sync>>,
}

impl<H: DebugHook> DapSession<H> {
    pub fn new(hook: Arc<H>) -> Self {
        Self {
            hook,
            breakpoint_lines: std::sync::Mutex::new(Vec::new()),
            source_path: std::sync::Mutex::new(None),
            paused_at_line: Arc::new(std::sync::atomic::AtomicI64::new(0)),
            program_output: Arc::new(ProgramOutput::default()),
            on_configuration_done: None,
        }
    }

    /// The buffer the debuggee's output lands in, for a launch callback to hand to its thread.
    pub fn program_output_handle(&self) -> Arc<ProgramOutput> {
        Arc::clone(&self.program_output)
    }

    /// Attach a callback run once on `configurationDone`, given the `program` path recorded by
    /// the preceding `launch` request (`None` if the client never sent one) and the breakpoint
    /// lines from the preceding `setBreakpoints` request. Builder-style so
    /// `crate::runner::real_session` can construct a fully-wired session in one expression.
    pub fn with_on_configuration_done(
        mut self,
        f: impl Fn(Option<String>, Vec<i64>) + Send + Sync + 'static,
    ) -> Self {
        self.on_configuration_done = Some(Box::new(f));
        self
    }

    /// Record that execution is now paused at `line` — called once a real hook's `should_pause`
    /// has actually blocked (see `crate::runner`'s monitor thread), so a subsequent `stackTrace`
    /// request reports the real paused location rather than a stale or default one.
    pub fn set_paused_line(&self, line: i64) {
        self.paused_at_line
            .store(line, std::sync::atomic::Ordering::SeqCst);
    }

    /// Shared handle to this session's `paused_at_line`, for a background monitor thread to
    /// update as it observes real pauses — see `crate::runner`.
    pub fn paused_at_line_handle(&self) -> Arc<std::sync::atomic::AtomicI64> {
        Arc::clone(&self.paused_at_line)
    }

    /// Handle one request, returning the `Response` to send back plus any `Event`s that should
    /// follow it (DAP allows/expects events alongside responses — e.g. `initialize` is
    /// typically followed by an `initialized` event once the adapter is ready for
    /// `setBreakpoints`).
    pub fn handle(&self, req: &Request) -> (Response, Vec<Event>) {
        match &req.command {
            Command::Initialize(_) => {
                let capabilities = Capabilities {
                    supports_configuration_done_request: Some(true),
                    supports_set_variable: Some(true),
                    supports_restart_request: Some(true),
                    ..Default::default()
                };
                (
                    ok_response(req, ResponseBody::Initialize(capabilities)),
                    vec![Event::Initialized],
                )
            }
            Command::Launch(args) => {
                // `program` (the .as file to debug) arrives as an editor-specific launch.json
                // field, not a named LaunchRequestArguments field — DAP's own spec leaves this
                // to each adapter, carried in `additional_data`.
                if let Some(data) = &args.additional_data {
                    if let Some(program) = data.get("program").and_then(|v| v.as_str()) {
                        *self.source_path.lock().unwrap() = Some(program.to_string());
                    }
                }
                (ack(req), vec![])
            }
            Command::SetBreakpoints(args) => {
                let lines: Vec<i64> = args
                    .breakpoints
                    .as_ref()
                    .map(|bps| bps.iter().map(|b| b.line).collect())
                    .unwrap_or_default();
                *self.breakpoint_lines.lock().unwrap() = lines.clone();

                let source_path = self.source_path.lock().unwrap().clone();
                let breakpoints: Vec<Breakpoint> = lines
                    .iter()
                    .map(|&line| Breakpoint {
                        verified: true,
                        line: Some(line),
                        source: Some(Source {
                            path: source_path.clone(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                    .collect();
                (
                    ok_response(
                        req,
                        ResponseBody::SetBreakpoints(responses::SetBreakpointsResponse {
                            breakpoints,
                        }),
                    ),
                    vec![],
                )
            }
            Command::ConfigurationDone => {
                if let Some(on_configuration_done) = &self.on_configuration_done {
                    let program = self.source_path.lock().unwrap().clone();
                    let lines = self.breakpoint_lines.lock().unwrap().clone();
                    on_configuration_done(program, lines);
                }
                (ack(req), vec![])
            }
            Command::Threads => {
                let threads = vec![Thread {
                    id: 1,
                    name: "kuu".to_string(),
                }];
                (
                    ok_response(
                        req,
                        ResponseBody::Threads(responses::ThreadsResponse { threads }),
                    ),
                    vec![],
                )
            }
            Command::Continue(_) => {
                self.set_paused_line(0);
                self.hook.continue_execution();
                (
                    ok_response(
                        req,
                        ResponseBody::Continue(responses::ContinueResponse {
                            all_threads_continued: Some(true),
                        }),
                    ),
                    vec![Event::Continued(ContinuedEventBody {
                        thread_id: 1,
                        all_threads_continued: Some(true),
                    })],
                )
            }
            Command::Next(_) => {
                self.set_paused_line(0);
                self.hook.step_over();
                self.hook.resume();
                (
                    ack(req),
                    vec![Event::Continued(ContinuedEventBody {
                        thread_id: 1,
                        all_threads_continued: Some(true),
                    })],
                )
            }
            Command::StepIn(_) => {
                self.set_paused_line(0);
                self.hook.step_in();
                self.hook.resume();
                (
                    ack(req),
                    vec![Event::Continued(ContinuedEventBody {
                        thread_id: 1,
                        all_threads_continued: Some(true),
                    })],
                )
            }
            Command::StepOut(_) => {
                self.set_paused_line(0);
                self.hook.step_out();
                self.hook.resume();
                (
                    ack(req),
                    vec![Event::Continued(ContinuedEventBody {
                        thread_id: 1,
                        all_threads_continued: Some(true),
                    })],
                )
            }
            Command::Pause(_) => {
                self.hook.request_pause();
                (ack(req), vec![])
            }
            Command::Evaluate(args) => match self.hook.evaluate(&args.expression) {
                Some(result) => (
                    ok_response(
                        req,
                        ResponseBody::Evaluate(responses::EvaluateResponse {
                            result,
                            variables_reference: 0,
                            ..Default::default()
                        }),
                    ),
                    vec![],
                ),
                None => (req.clone().error("usemi wa evaluate hakipatikani"), vec![]),
            },
            Command::SetVariable(args) => {
                if args.variables_reference != 1 {
                    return (
                        req.clone().error("rejea ya vigeu haiwezi kuhaririwa"),
                        vec![],
                    );
                }
                match self.hook.set_variable(&args.name, &args.value) {
                    Some(value) => (
                        ok_response(
                            req,
                            ResponseBody::SetVariable(responses::SetVariableResponse {
                                value,
                                ..Default::default()
                            }),
                        ),
                        vec![],
                    ),
                    None => (
                        req.clone()
                            .error("kigeu hakipatikani au hakiwezi kubadilishwa"),
                        vec![],
                    ),
                }
            }
            Command::Restart(_) => {
                let Some(on_configuration_done) = &self.on_configuration_done else {
                    return (
                        req.clone()
                            .error("kuanzisha upya kunahitaji kipindi cha utatuzi halisi"),
                        vec![],
                    );
                };
                self.hook.restart();
                self.set_paused_line(0);
                let program = self.source_path.lock().unwrap().clone();
                let lines = self.breakpoint_lines.lock().unwrap().clone();
                on_configuration_done(program, lines);
                (ack(req), vec![])
            }
            Command::StackTrace(args) => {
                let source_path = self.source_path.lock().unwrap().clone();
                let line = self
                    .paused_at_line
                    .load(std::sync::atomic::Ordering::SeqCst);
                // The hook's own call stack, innermost frame first as DAP wants it. A hook that
                // tracks no frames gets the single paused frame it always had.
                let mut frames: Vec<(String, i64)> = self
                    .hook
                    .stack_frames()
                    .into_iter()
                    .rev()
                    .map(|frame| (frame.function, frame.line as i64))
                    .collect();
                if frames.is_empty() {
                    frames.push(("kuu".to_string(), line));
                }
                let total_frames = frames.len() as i64;
                let start = args.start_frame.unwrap_or(0).clamp(0, total_frames) as usize;
                let end = match args.levels {
                    Some(levels) if levels > 0 => (start + levels as usize).min(frames.len()),
                    _ => frames.len(),
                };
                let stack_frames: Vec<StackFrame> = frames
                    .into_iter()
                    .enumerate()
                    .skip(start)
                    .take(end - start)
                    .map(|(index, (name, line))| StackFrame {
                        // Frame ids only need to be unique within this session.
                        id: (total_frames - index as i64),
                        name,
                        source: Some(Source {
                            path: source_path.clone(),
                            ..Default::default()
                        }),
                        line,
                        column: 0,
                        ..Default::default()
                    })
                    .collect();
                (
                    ok_response(
                        req,
                        ResponseBody::StackTrace(responses::StackTraceResponse {
                            stack_frames,
                            total_frames: Some(total_frames),
                        }),
                    ),
                    vec![],
                )
            }
            Command::Scopes(_) => {
                let scopes = vec![Scope {
                    name: "Locals".to_string(),
                    variables_reference: 1,
                    expensive: false,
                    ..Default::default()
                }];
                (
                    ok_response(
                        req,
                        ResponseBody::Scopes(responses::ScopesResponse { scopes }),
                    ),
                    vec![],
                )
            }
            Command::Variables(_) => {
                let variables: Vec<Variable> = self
                    .hook
                    .current_bindings()
                    .into_iter()
                    .map(|(name, value)| Variable {
                        name,
                        value,
                        variables_reference: 0,
                        ..Default::default()
                    })
                    .collect();
                (
                    ok_response(
                        req,
                        ResponseBody::Variables(responses::VariablesResponse { variables }),
                    ),
                    vec![],
                )
            }
            Command::Disconnect(_) => {
                let events = if self.program_output.claim_terminated() {
                    vec![Event::Terminated(None)]
                } else {
                    Vec::new()
                };
                (ack(req), events)
            }
            other => (
                req.clone()
                    .error(&format!("amri haijatekelezwa: {}", command_name(other))),
                vec![],
            ),
        }
    }

    /// The breakpoint lines currently configured (last `setBreakpoints` call) — exposed so a
    /// real evaluator integration can read them when constructing its own `DebugHook`
    /// implementation (the trait itself has no "get breakpoints" method; this is `pata-dap`'s
    /// own bookkeeping, read by whatever wires a real hook to this session).
    pub fn breakpoint_lines(&self) -> Vec<i64> {
        self.breakpoint_lines.lock().unwrap().clone()
    }

    pub fn hook(&self) -> &Arc<H> {
        &self.hook
    }
}

/// Build a successful response carrying `body` — thin wrapper over the `dap` crate's own
/// `Request::success` (which consumes `self`), so call sites can pass `req: &Request` without
/// needing to clone at every call site themselves.
fn ok_response(req: &Request, body: ResponseBody) -> Response {
    req.clone().success(body)
}

/// An acknowledgement-only response — thin wrapper over the `dap` crate's own `Request::ack()`,
/// which picks the correct empty/marker `ResponseBody` per command automatically (e.g.
/// `ResponseBody::Attach`, `ResponseBody::ConfigurationDone`) rather than always `None`.
/// Falls back to a bodyless success response if `ack()` doesn't recognize the command (shouldn't
/// happen for the commands this module actually calls it on: `launch`, `configurationDone`,
/// `disconnect`).
fn ack(req: &Request) -> Response {
    req.clone().ack().unwrap_or_else(|_| Response {
        request_seq: req.seq,
        success: true,
        message: None,
        body: None,
        error: None,
    })
}

/// Bare command name for an unimplemented-command error message — debug-formatting the whole
/// `Command` (with its arguments) would be noisy there.
fn command_name(cmd: &Command) -> &'static str {
    match cmd {
        Command::Attach(_) => "attach",
        Command::Next(_) => "next",
        Command::StepIn(_) => "stepIn",
        Command::StepOut(_) => "stepOut",
        Command::Pause(_) => "pause",
        Command::Evaluate(_) => "evaluate",
        Command::SetVariable(_) => "setVariable",
        Command::Restart(_) => "restart",
        _ => "haijulikani",
    }
}

/// Run the DAP server loop over `input`/`output` (real stdio in `main.rs`, or an in-memory
/// buffer pair in tests) until the input stream closes or a `disconnect` request is handled,
/// constructing a plain `DapSession` around `hook` with no `configurationDone` launch wiring
/// (real launches go through `run_session` with a session built by `crate::runner::real_session`,
/// which does wire it). This loop only answers DAP protocol requests against `session`'s state —
/// `should_pause` itself is driven entirely by whatever is actually running the target program
/// (the evaluator's own statement-execution loop, once one is attached), never by this loop.
pub fn run<H, R, W>(hook: Arc<H>, input: R, output: W)
where
    H: DebugHook,
    R: Read,
    W: Write + Send,
{
    run_session(Arc::new(DapSession::new(hook)), input, output);
}

/// Like `run`, but driven by an already-built `session` (e.g. `crate::runner::real_session`'s
/// output, with its `configurationDone` launch callback already attached) rather than
/// constructing a bare one from a hook.
pub fn run_session<H, R, W>(session: Arc<DapSession<H>>, input: R, output: W)
where
    H: DebugHook,
    R: Read,
    W: Write + Send,
{
    let input = crate::input::NormalizeInput::new(input);
    let mut server = dap::server::Server::new(BufReader::new(input), BufWriter::new(output));
    let output = Arc::clone(&server.output);
    let output_after = Arc::clone(&output);
    let program_after = session.program_output_handle();
    let paused_at_line = session.paused_at_line_handle();
    let program_output = session.program_output_handle();
    let session_for_monitor = Arc::clone(&session);
    let stop_monitor = Arc::new(AtomicBool::new(false));
    let monitor_stop = Arc::clone(&stop_monitor);
    std::thread::scope(|scope| {
        let monitor = scope.spawn(move || {
            let mut previous_generation = 0;
            while !monitor_stop.load(Ordering::SeqCst) {
                // Read the pause and run state before draining output: whatever the debuggee
                // printed before it paused or ended is then already captured, so it is sent first.
                let line = session_for_monitor
                    .hook()
                    .paused_at_line()
                    .map_or(0, |line| line as i64);
                paused_at_line.store(line, Ordering::SeqCst);
                let generation = session_for_monitor.hook().pause_generation();
                let stopped = line > 0 && generation > previous_generation;
                if line > 0 {
                    previous_generation = generation;
                }
                if !flush_run(&output, &program_output) {
                    break;
                }
                if stopped {
                    let reason = match session_for_monitor.hook().pause_reason() {
                        Some(DebugPauseReason::Step) => StoppedEventReason::Step,
                        Some(DebugPauseReason::Pause) => StoppedEventReason::Pause,
                        _ => StoppedEventReason::Breakpoint,
                    };
                    let event = Event::Stopped(StoppedEventBody {
                        reason,
                        description: None,
                        thread_id: Some(1),
                        preserve_focus_hint: None,
                        text: None,
                        all_threads_stopped: Some(true),
                        hit_breakpoint_ids: None,
                    });
                    if !send(&output, event, "stopped") {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        loop {
            match server.poll_request() {
                Ok(Some(req)) => {
                    let is_disconnect = matches!(req.command, Command::Disconnect(_));
                    let (response, events) = session.handle(&req);
                    if server.respond(response).is_err() {
                        break;
                    }
                    for event in events {
                        if server.send_event(event).is_err() {
                            break;
                        }
                    }
                    if is_disconnect {
                        break;
                    }
                }
                Ok(None) => break,
                // A request that does not parse is skipped; the rest of the stream still works.
                Err(dap::errors::ServerError::ParseError(error)) => {
                    eprintln!("pata-dap: ombi lisilosomeka: {error:?}");
                }
                Err(error) => {
                    eprintln!("pata-dap: hitilafu ya kusoma: {error}");
                    break;
                }
            }
        }
        stop_monitor.store(true, Ordering::SeqCst);
        if monitor.join().is_err() {
            eprintln!("pata-dap: stopped-event monitor thread panicked");
        }
        // Output and the run's end that came after the monitor's last pass (a disconnect can
        // arrive within one of its ticks of the debuggee printing).
        flush_run(&output_after, &program_after);
    });
}

/// Send one event; false when the client has gone away.
fn send<W: Write + Send>(
    output: &std::sync::Mutex<dap::server::ServerOutput<W>>,
    event: Event,
    what: &str,
) -> bool {
    match output.lock() {
        Ok(mut output) => match output.send_event(event) {
            Ok(()) => true,
            Err(error) => {
                eprintln!("pata-dap: failed to send {what} event: {error}");
                false
            }
        },
        Err(_) => {
            eprintln!("pata-dap: failed to lock DAP output for {what} event");
            false
        }
    }
}

/// Send what the debuggee has printed as `output` events, in order, then — once its run has
/// ended — `exited` and `terminated` (the first claim only). The run's end is read before the
/// output is taken, so a finished run's output is all sent. False when the client has gone away.
fn flush_run<W: Write + Send>(
    output: &std::sync::Mutex<dap::server::ServerOutput<W>>,
    program: &ProgramOutput,
) -> bool {
    let exit_code = program.exit_code();
    for line in program.take() {
        let category = if line.stderr {
            OutputEventCategory::Stderr
        } else {
            OutputEventCategory::Stdout
        };
        let event = Event::Output(OutputEventBody {
            category: Some(category),
            output: format!("{}\n", line.text),
            ..Default::default()
        });
        if !send(output, event, "output") {
            return false;
        }
    }
    if let Some(exit_code) = exit_code {
        if program.claim_terminated() {
            let exited = Event::Exited(ExitedEventBody { exit_code });
            return send(output, exited, "exited")
                && send(output, Event::Terminated(None), "terminated");
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_hook::MockHook;
    use dap::requests::{
        ContinueArguments, InitializeArguments, LaunchRequestArguments, ScopesArguments,
        SetBreakpointsArguments, StackTraceArguments, VariablesArguments,
    };
    use dap::types::SourceBreakpoint;

    fn session() -> DapSession<MockHook> {
        DapSession::new(Arc::new(MockHook::new()))
    }

    fn req(seq: i64, command: Command) -> Request {
        Request { seq, command }
    }

    #[test]
    fn initialize_responds_with_capabilities_and_an_initialized_event() {
        let s = session();
        let (resp, events) = s.handle(&req(1, Command::Initialize(InitializeArguments::default())));
        assert!(resp.success);
        assert!(matches!(resp.body, Some(ResponseBody::Initialize(_))));
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], Event::Initialized));
    }

    #[test]
    fn launch_acknowledges_and_stores_the_program_path() {
        let s = session();
        let args = LaunchRequestArguments {
            no_debug: None,
            restart_data: None,
            additional_data: Some(serde_json::json!({"program": "/tmp/mfano.as"})),
        };
        let (resp, _) = s.handle(&req(2, Command::Launch(args)));
        assert!(resp.success);

        // The stored path surfaces in a later stackTrace response's Source.
        let (st_resp, _) = s.handle(&req(
            3,
            Command::StackTrace(StackTraceArguments {
                thread_id: 1,
                start_frame: None,
                levels: None,
                format: None,
            }),
        ));
        let ResponseBody::StackTrace(body) = st_resp.body.unwrap() else {
            panic!("expected StackTrace body")
        };
        assert_eq!(
            body.stack_frames[0]
                .source
                .as_ref()
                .unwrap()
                .path
                .as_deref(),
            Some("/tmp/mfano.as")
        );
    }

    #[test]
    fn set_breakpoints_returns_one_verified_breakpoint_per_line() {
        let s = session();
        let args = SetBreakpointsArguments {
            source: dap::types::Source::default(),
            breakpoints: Some(vec![
                SourceBreakpoint {
                    line: 5,
                    ..Default::default()
                },
                SourceBreakpoint {
                    line: 9,
                    ..Default::default()
                },
            ]),
            #[allow(deprecated)]
            lines: None,
            source_modified: None,
        };
        let (resp, _) = s.handle(&req(4, Command::SetBreakpoints(args)));
        assert!(resp.success);
        let ResponseBody::SetBreakpoints(body) = resp.body.unwrap() else {
            panic!("expected SetBreakpoints body")
        };
        assert_eq!(body.breakpoints.len(), 2);
        assert!(body.breakpoints.iter().all(|b| b.verified));
        assert_eq!(body.breakpoints[0].line, Some(5));
        assert_eq!(body.breakpoints[1].line, Some(9));

        assert_eq!(s.breakpoint_lines(), vec![5, 9]);
    }

    #[test]
    fn continue_resumes_the_hook() {
        let hook = Arc::new(MockHook::new());
        let s = DapSession::new(Arc::clone(&hook));

        // Pause the hook on a background thread, then continue via the session and confirm the
        // pause actually released -- a real behavioral check, not just "the call didn't error."
        hook.set_breakpoints(vec![3]);
        let hook_for_pause = Arc::clone(&hook);
        let pause_thread = std::thread::spawn(move || hook_for_pause.should_pause(3));

        for _ in 0..100 {
            if hook.did_pause() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(hook.did_pause());

        let (resp, _) = s.handle(&req(
            5,
            Command::Continue(ContinueArguments {
                thread_id: 1,
                single_thread: None,
            }),
        ));
        assert!(resp.success);
        assert!(
            pause_thread.join().unwrap(),
            "continue must have released the paused thread"
        );
    }

    #[test]
    fn stack_trace_reports_the_last_paused_line() {
        let s = session();
        s.set_paused_line(42);
        let (resp, _) = s.handle(&req(
            6,
            Command::StackTrace(StackTraceArguments {
                thread_id: 1,
                start_frame: None,
                levels: None,
                format: None,
            }),
        ));
        let ResponseBody::StackTrace(body) = resp.body.unwrap() else {
            panic!("expected StackTrace body")
        };
        assert_eq!(body.stack_frames[0].line, 42);
    }

    #[test]
    fn scopes_returns_a_locals_scope() {
        let s = session();
        let (resp, _) = s.handle(&req(7, Command::Scopes(ScopesArguments { frame_id: 1 })));
        let ResponseBody::Scopes(body) = resp.body.unwrap() else {
            panic!("expected Scopes body")
        };
        assert_eq!(body.scopes.len(), 1);
        assert_eq!(body.scopes[0].name, "Locals");
    }

    #[test]
    fn variables_reflects_the_hooks_real_bindings() {
        let hook = Arc::new(MockHook::new());
        hook.set_bindings(vec![("jumla".to_string(), "10".to_string())]);
        let s = DapSession::new(hook);

        let (resp, _) = s.handle(&req(
            8,
            Command::Variables(VariablesArguments {
                variables_reference: 1,
                filter: None,
                start: None,
                count: None,
                format: None,
            }),
        ));
        let ResponseBody::Variables(body) = resp.body.unwrap() else {
            panic!("expected Variables body")
        };
        assert_eq!(body.variables.len(), 1);
        assert_eq!(body.variables[0].name, "jumla");
        assert_eq!(body.variables[0].value, "10");
    }

    #[test]
    fn disconnect_acknowledges_and_sends_a_terminated_event() {
        let s = session();
        let (resp, events) = s.handle(&req(9, Command::Disconnect(Default::default())));
        assert!(resp.success);
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], Event::Terminated(_)));
    }

    #[test]
    fn an_unimplemented_command_returns_a_real_error_response() {
        let s = session();
        let (resp, _) = s.handle(&req(10, Command::Attach(Default::default())));
        assert!(
            !resp.success,
            "an unimplemented command must fail, not silently succeed"
        );
        assert!(matches!(
            resp.message,
            Some(responses::ResponseMessage::Error(_))
        ));
    }

    /// Full end-to-end: real DAP wire-protocol bytes (`Content-Length: N\r\n\r\n<json>`) in,
    /// real wire-protocol bytes out — through the actual `run()` stdio loop, not just
    /// `DapSession::handle` in isolation. Matches the `dap` crate's own `server.rs` test pattern.
    #[test]
    fn run_handles_a_real_wire_protocol_request_end_to_end() {
        let request_json =
            r#"{"seq":1,"type":"request","command":"initialize","arguments":{"adapterID":"test"}}"#;
        let input = format!(
            "Content-Length: {}\r\n\r\n{}",
            request_json.len(),
            request_json
        );

        let mut output = Vec::new();
        let hook = Arc::new(MockHook::new());
        run(hook, std::io::Cursor::new(input.into_bytes()), &mut output);

        let output_str = String::from_utf8(output).expect("valid utf8 output");
        assert!(
            output_str.contains("Content-Length:"),
            "output should be real wire-protocol framed, got: {output_str}"
        );
        assert!(output_str.contains("\"success\":true"), "got: {output_str}");
    }
}

#[cfg(test)]
mod run_end_tests {
    use super::*;

    /// A writer whose bytes the test can read back after the server has written to it.
    #[derive(Clone, Default)]
    struct Shared(Arc<std::sync::Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// The events a server wrote, as their JSON bodies.
    fn written(shared: &Shared) -> String {
        String::from_utf8(shared.0.lock().unwrap().clone()).unwrap()
    }

    /// A run that printed, then stopped with an error, is sent in order: its stdout lines, its
    /// error on stderr, then `exited` with the exit code and one `terminated`. Repeated flushes
    /// send nothing more.
    #[test]
    fn a_finished_run_sends_its_output_then_exited_and_terminated_once() {
        let shared = Shared::default();
        let server = dap::server::Server::new(std::io::BufReader::new(std::io::empty()), std::io::BufWriter::new(shared.clone()));
        let program = ProgramOutput::default();
        program.start_run();
        program.push("kabla".to_string());
        program.push_error("boom".to_string());
        program.finish(1);

        assert!(flush_run(&server.output, &program));
        assert!(flush_run(&server.output, &program));

        let out = written(&shared);
        let kabla = out.find("kabla").expect("stdout line sent");
        let boom = out.find("boom").expect("error sent");
        let exited = out.find("\"exited\"").expect("exited sent");
        assert!(kabla < boom && boom < exited, "{out}");
        assert!(out.contains("\"stderr\""), "{out}");
        assert!(out.contains("\"exitCode\":1"), "{out}");
        assert_eq!(out.matches("\"terminated\"").count(), 1, "{out}");
    }

    /// A run still going sends its output but no `exited`, and a new run starts over.
    #[test]
    fn a_running_program_sends_no_exit_and_a_new_run_resets() {
        let shared = Shared::default();
        let server = dap::server::Server::new(std::io::BufReader::new(std::io::empty()), std::io::BufWriter::new(shared.clone()));
        let program = ProgramOutput::default();
        program.start_run();
        program.push("a".to_string());
        assert!(flush_run(&server.output, &program));
        assert!(!written(&shared).contains("exited"));
        assert_eq!(program.exit_code(), None);

        program.finish(0);
        assert!(flush_run(&server.output, &program));
        assert!(written(&shared).contains("\"exited\""));

        program.start_run();
        assert_eq!(program.exit_code(), None);
        assert!(program.claim_terminated());
    }
}
