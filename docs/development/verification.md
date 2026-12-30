# Verification Matrix

Run the smallest checks that prove the changed contract, then expand only when the change crosses a repository boundary. [`.github/workflows/checks.yml`](../../.github/workflows/checks.yml) is the source of truth for the automated gate: Rust formatting, a workspace-wide `cargo check`/`cargo test`, a Windows build of the Windows-only crates, locale completeness audits, and the repository script tests. The Windows portable package is built by [`.github/workflows/windows-x64-portable.yml`](../../.github/workflows/windows-x64-portable.yml).

## Baseline

Run these before handing off any Rust change:

```sh
git diff --check
cargo fmt --check
```


| Change area | Focused evidence |
| --- | --- |
| Documentation | Validate relative paths and section anchors, then run `git diff --check` on the edited docs. No Rust compilation. |
| Locale keys or new translation calls | Update all [11 locale catalogs](../../crates/foundation/oxideterm-i18n/locales/), then run [`python3 scripts/quality/audit_i18n.py`](../../scripts/quality/audit_i18n.py) once. Inspect the rendered strings if wording, placeholders or fit changed. A locale-only audit does not need a crate build. |
| New or modified Rust test | Run [`python3 scripts/quality/audit_tests.py`](../../scripts/quality/audit_tests.py) once, then the relevant test or test group; confirm a nonzero match. |
| Feature UI, settings, IDE or host tools | Start in the owning `oxideterm-gpui-*` crate. Check the real action, selection and result. For IDE changes, exercise the affected local/SFTP/agent file backend. For host tools, confirm the operation is bound to the selected host/runtime. Test the desktop shell only when its integration changed. |
| Terminal behavior or graphics | Choose `oxideterm-gpui-terminal-view` for view layout, selection or paint, `oxideterm-gpui-terminal` for session and transport integration, and the owning parser/model crate for byte semantics. Exercise the affected shell, TUI or graphics fixture. |
| SSH, forwarding and reconnect | Test the changed registry, routing, or protocol crate. In a shared-node scenario, close just one consumer and prove that another still works. Test explicit disconnect and reconnect separately. |
| Remote desktop and audio | Use `oxideterm-remote-desktop` for protocol and frame queue, `oxideterm-gpui-remote-desktop` for session, viewer or input, and `oxideterm-pcm-audio` for PCM routing. For negotiated features, test the affected helper plugin and server with the native viewer. |
| Public MCP or plugins | Verify the actual dispatch boundary: approved request and intended target for Public MCP, compatible package discovery or real host capability for plugins. Use the owning runtime/adapter test rather than retesting a helper alone. |
| Browser / Wasm | `cargo check -p oxideterm-gpui-web --target wasm32-unknown-unknown`; run the affected browser route using the [local browser setup](local-development.md#browser-wasm). A native build does not check this target. |
| Framework or native integration | Check the affected backend on its target host; see [GPUI maintenance](gpui.md). Exercise the native window, input, compositor or renderer path that changed. |
| Repository scripts and packages | Run the matching test in [`scripts/tests/`](../../scripts/tests/) or [`scripts/quality/tests/`](../../scripts/quality/tests/); for Git-dependency changes, build the affected crate and review the lockfile update. This fork does not support Nix packaging (see [`nix/README.md`](../../nix/README.md)), so no Nix verification is required. |


Complete a coherent set of implementation, caller, and test changes before checking it. Reuse successful results while their source, dependencies, configuration, and environment are unchanged. A successful Clippy run already establishes compilation for that configuration; do not follow it with a duplicate `cargo check`. Launch the application only for the manual acceptance that needs it, not after every edit.

## Focused Changes

| Change area | Required focused verification | Manual verification when applicable |
| --- | --- | --- |
| Shared UI, workspace, settings UI | `cargo check -p oxideterm-gpui-app` | Focus, typing, paste, Escape, Enter, Tab and Shift+Tab; confirm the terminal does not receive modal input |
| Terminal behavior or rendering | `cargo test -p oxideterm-gpui-terminal` and the relevant terminal-model check | Selection, scrolling, alternate screen, resize, and the affected shell or TUI workflow |
| SSH, SFTP, forwarding, reconnect | The focused crate tests, then `cargo check -p oxideterm-gpui-app` | Close one consumer while another remains active; explicit disconnect; reconnect and failure cleanup |
| Settings, themes, or locale keys | `python scripts/quality/audit_i18n.py` plus the affected crate check | Inspect every changed locale in the relevant view |
| macOS framework code | `cargo check -p gpui_platform_macos` and `cargo check -p oxideterm-gpui-app` | Native window, input, cursor, and renderer behavior |
| Windows framework code | `cargo check -p gpui_platform_windows` and `cargo check -p oxideterm-gpui-app` on Windows | IME, pointer capture, cursor recovery, titlebar, and Direct3D behavior |
| Linux framework code | Relevant Linux crate and application checks | Both affected compositor paths: Wayland and/or X11 |
| Repository scripts or workflows | The matching script test module | Dispatch only the workflow needed by the change |
| Git dependencies | Build the affected crate (`cargo check -p <crate>`) and review the `Cargo.lock` change | Confirm the pinned revision matches intent |
| Documentation only | Relative links, referenced paths, locale/route parity, and `git diff --check`; build the docs website when changed | Inspect changed website pages; no Rust build |

## Selecting The Scope

- A localized UI wording or layout change needs the owning application check and the locale audit; it does not need a terminal benchmark.
- A terminal parser or viewport change needs its focused tests and a manual terminal workload; it does not automatically need all remote-desktop checks.
- A connection ownership change needs a consumer-lifecycle scenario even when unit tests pass, because the high-risk contract is what remains alive after one surface closes.
- A framework change needs the platform checks for every modified backend and a manual check on the platform where the defect was reproduced.

When an existing test already covers the contract, run it rather than adding a duplicate. Add a new test only when the failure can be represented stably without a live server, GPU-specific timing, or private credentials.

## Manual Checklists

### Focus, Modals, And Text Fields

Check typing, paste, selection, Escape, Enter, Tab, Shift+Tab, click-away behavior, and the return of focus to the previous owner. Confirm that a terminal behind a modal receives none of these keystrokes.

### Terminal And Terminal Graphics

Check normal output, a long scrolling workload, selection, resize, alternate screen, UTF-8 text, and the affected image or color protocol if one changed. Test with the actual shell or TUI named in the report whenever possible.

### Shared SSH Runtime

Open two consumers for the same node, then close one. Confirm that the remaining terminal, SFTP surface, or forward continues to work. Test explicit disconnect and reconnect separately; they have different ownership consequences.

### Tab Scopes, Search, and Motion

For tab-scope changes, cover mixed-pane membership, visible-only navigation/closing/reordering, empty scopes, and window moves while hidden work continues. For search/input changes, cover multiline paste, explicit newline insertion, replacement captures, independent undo, horizontal scrolling, and IME coordinates. For motion changes, use the existing controllable-clock tests for interruption/reversal and Off/Reduced behavior, then inspect the actual transition once the edits are complete.

### Remote Desktop Displays

Check the affected plugin and host together. Distinguish single-monitor viewport resize from all-monitor topology. Exercise external-display changes, laptop-lid state, scaling, and reconnect when those paths changed. Compare remote screenshots with local viewer output and reported remote dimensions to identify cropping.

### Platform Windowing

For pointer and titlebar work, move the pointer outside the window while pressed, switch focus, return, and verify no stuck cursor, pressed control, capture, or drag state remains. For IME work, verify composition start, commit, cancellation, and focus changes.

## Full Repository Boundary

Run the CI-equivalent Rust checks when the change affects shared primitives, workspace-wide types, dependency wiring, or several crates:

```sh
cargo check --workspace --all-targets
cargo fmt --check
cargo test --workspace
python scripts/quality/audit_i18n.py
```

Do not add tests merely to increase coverage. Add a focused regression test when the bug has a stable, observable contract; use the existing closest test module rather than inventing a new test framework.

## CI Mapping

[`.github/workflows/checks.yml`](../../.github/workflows/checks.yml) is the automated gate. Its jobs run Rust formatting; a workspace-wide `cargo check --workspace --all-targets` and `cargo test --workspace` (scoped by [`scripts/ci/rust-scope.cjs`](../../scripts/ci/rust-scope.cjs), which skips the Rust jobs for documentation-only changes); a Windows build on `windows-2022` that compiles `gpui_platform_windows`, `oxideterm-portable-runtime`, and `oxideterm-gpui-app` and runs the portable-runtime tests; locale and crate-version audits; and the repository script tests.

CI uses the following execution policy:

- Pull requests to `main` and pushes to `main` run the same gate; pushes are additionally limited by path to Rust sources, scripts, manifests, the workflow itself, and `.github/actions/**` / `.github/scripts/**`.
- The gate is skipped for draft pull requests only through the `pull_request` activity types; `ready_for_review` starts it and `converted_to_draft` cancels superseded work through the concurrency group.
- Newer commits replace stale checks for the same ref, so a force-push cancels the previous run of that ref.
- The Windows portable package is built by [`.github/workflows/windows-x64-portable.yml`](../../.github/workflows/windows-x64-portable.yml) on pushes to `main` and on manual dispatch. It compiles the application and verifies the package contents.

Nix builds are not automated (this fork does not support Nix packaging), and the `agent/` directory is a separate Cargo workspace outside `checks.yml`: verify it manually with `cargo check --manifest-path agent/Cargo.toml` and `cargo test --manifest-path agent/Cargo.toml` before a release, and state plainly which checks were executed.
