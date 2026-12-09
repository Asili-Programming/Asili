# DAP (Debug Adapter Protocol)

**Real step-through debugging works end-to-end.**

`pata/dap` is a real, tested binary crate (`pata-dap`) implementing `initialize`, `launch`,
`setBreakpoints`, `configurationDone`, `continue`, `next`/`stepIn`/`stepOut`, `pause`, `stackTrace`,
`scopes`, `variables`, `setVariable`, `evaluate`, `restart`, `threads` and `disconnect`, and the
`stopped`, `output`, `exited` and `terminated` events. It is not the full DAP spec (no watch
expressions or conditional breakpoints). It runs over real stdio using the `dap` crate for
wire-protocol (de)serialization, structurally mirroring `pata-lsp/src/server.rs`'s shape even
though DAP and LSP are different protocols.

## What's real

- The full request/response/event protocol handling, verified end-to-end against real
  `Content-Length`-framed wire bytes (`pata/dap/src/server.rs`'s own tests).
- **A real `DebugHook` implementation, in `core/evaluator` itself**
  (`asili_evaluator::debug_hook::RealDebugHook`), wired directly into the interpreter's
  statement-execution loop (`eval_stmt_impl`, via `Runtime::debug_hook`) — a breakpoint genuinely
  pauses the executing thread (blocking on a `Mutex<bool>` + `Condvar`, not polling), `resume()`
  genuinely unblocks it from another thread, and `current_bindings()` reflects the real, live
  `Env` at the paused line (snapshotted immediately before the pause check).
- **`pata-dap` actually launches and runs the target program.** A `launch` naming a `.as` file,
  followed by `setBreakpoints` and `configurationDone`, compiles that file (lex → parse — single
  file only, no project/dependency resolution) and runs it with `RealDebugHook` attached via
  `asili_evaluator::run_main_with_debug_hook` (`pata/dap/src/runner.rs`). A lightweight monitor
  thread mirrors the hook's real paused-line into the session's own `stackTrace`-facing state.
- Verified two ways: `pata/dap/src/runner.rs`'s own integration test drives a real `launch`/
  `setBreakpoints`/`configurationDone` sequence against a real temp `.as` file and asserts the
  program genuinely pauses at the configured line; and manually, against the compiled `pata-dap`
  binary over a live stdio pipe with a full `initialize`→`launch`→`setBreakpoints`→
  `configurationDone`→`stackTrace`(polled until paused)→`variables`→`continue`→`disconnect`
  session — `variables` returned real bound values (`a: "Namba(1.0)"`, matching the program having
  already executed `weka a = 1` but not yet the breakpointed `weka b = 2`), not canned data.

- **Program output is DAP output, in order.** The debuggee runs in its own process, and its
  `chapisha` output is captured (`asili_evaluator::ProgramOutputCapture`) and sent as `output`
  events (category `stdout`), before the `stopped` event it led to. Runtime errors go to `stderr`.
  A finished run sends `exited` then `terminated`, once.
- **`stackTrace` lists every live frame, innermost first.** A debug build records each
  statement's function and call depth (`DebugHook::record_frame`); `startFrame` and `levels` are
  honoured. Release builds are unchanged.

## Where `DebugHook` lives, and why

The trait moved from `pata/dap/src/hook.rs` into `core/evaluator/src/debug_hook.rs`. `core/`
crates never depend on `pata/` crates in this project — but `core/evaluator` is the crate that
needs to *implement* the trait (inside its own statement-execution loop), so the trait itself has
to live somewhere `core/evaluator` can reach without a `pata/` dependency. `pata-dap` depends on
`asili-evaluator` instead (the normal direction — matching `pata-cli`/`pata-runner`'s existing
precedent) and re-exports `DebugHook` from there rather than keeping a second copy.

```rust
pub trait DebugHook: Send + Sync {
    fn record_bindings(&self, bindings: Vec<(String, String)>);
    fn record_frame(&self, call_depth: u64, function: &str, line: usize); // default: no-op
    fn stack_frames(&self) -> Vec<DebugFrame>;                          // default: empty
    fn should_pause(&self, line: usize) -> bool;
    fn should_pause_at(&self, line: usize, call_depth: u64) -> bool;    // stepping by depth
    fn resume(&self);
    fn set_variable(&self, name: &str, value: &str) -> Option<String>;  // default: None
    fn evaluate(&self, expression: &str) -> Option<String>;             // default: None
}
```

(Most methods have defaults so a test double implements only what it uses. `record_bindings`
exists because the evaluator pushes a fresh snapshot in immediately before `should_pause` might
block, since the trait method takes no live `&Env` reference of its own.)

`MockHook` (`pata/dap/src/mock_hook.rs`) still exists and is still useful: a canned test double
for exercising the DAP wire protocol independent of compiling/running a real program.

## What's still out of scope

No watch expressions or conditional breakpoints — breakpoints are line-only,
statement-granularity. `launch` compiles a single file only (no `leta`-import
resolution via `pata-core`, no `pata.toml`-aware project build) — debugging a multi-file project
would need that extension. See `docs/design/pata-implementation-spec.md` Section 20 for the
original design rationale (why a separate crate, what was deliberately left out of the first
pass) and `docs/design/implementation-status.md` for where this sits relative to other work.
