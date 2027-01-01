# netui

Terminal network manager in Rust, for systemd-networkd, systemd-resolved and iwd.

## Layout
- `src/main.rs`: start and event loop. `src/app/`: state and rules. `profiles.rs` holds what was saved
  and kept, `status.rs` the footer and the log.
- `src/input.rs`: keys. `src/ui.rs`: drawing. `src/terminal.rs`: the terminal.
- `src/model.rs`: networks, links, editor settings, targets. `src/event.rs`: what is sent to the app,
  and the effects that it returns.
- `src/actions/`: runs the effects, starts and ends every action. `connect.rs` joins and leaves a
  network, `forget.rs` forgets one, `apply.rs` tries, checks and keeps a profile.
- `src/backend/`: D-Bus access. `kept.rs` and `unkept.rs` hold what has to be undone.
- `src/behavior_tests/`: tests against mock services on a private bus (`mock_bus/`).
- `netui-helper/`: the root D-Bus service that stores profiles. `dist/`: its unit, D-Bus and polkit files.
- `tests/vm/`: NixOS VM test with the real services.
- `AUDIT.md` (untracked): findings, and the release plan in section 7. It is over 1,300 lines.

## Checks
Cargo is only in the dev shell. All of these have to pass before a commit:

    nix develop --offline -c cargo fmt --all --check
    nix develop --offline -c cargo clippy --workspace --all-targets -- -D warnings
    nix develop --offline -c cargo test --workspace
    nix develop --offline -c cargo audit

VM test, about 20 minutes, needs KVM: `nix build -L .#checks.x86_64-linux.netui-helper-vm`

## Safety
- Never install anything, run anything as root, ssh anywhere or change the host's network
  configuration. Test with the mocks or a throwaway VM. Do not start netui on the system bus.
- Commit each finished step, never push. Never commit `AUDIT.md`.
- Ask before any behavior change that the plan does not cover.

## Working
- Tests that describe a finding change in the commit that fixes it. Do not weaken others.
- Break new code on purpose to see that a test catches it, then restore it.
- Commit subjects look like `fix: ...`, `feat: ...`, `refactor: ...`, `test: ...`, in lower case.

## Saving tokens
- Read only what the step needs: search first, then read line ranges. Never read `AUDIT.md` whole.
- Run single tests while working, all checks once at the end. Show only failures and totals.
- Report briefly. Do not paste code or logs that are in the repository.
