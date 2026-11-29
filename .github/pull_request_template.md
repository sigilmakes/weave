## Ownership compliance

<!-- Crate scope/non-goals/public API + dependency direction per AGENTS.md -->

## What changed

## Visible-change evidence (merge gate for user-visible surfaces)

<!-- Per the AGENTS.md merge gates: show the fixture that covers the change and what it produces. -->
- [ ] Rendered output: the frame/transcript fixture or headless test that covers every touched surface
- [ ] Interactive behavior: the input path checked (keys, mouse, timing) and how it was observed
- [ ] Wire parity: the protocol bytes or capture for a wire change
- [ ] User-visible invariants: each user action the change touches, and its visible result

<!-- If a checked box does not apply (pure refactor, docs, internal crate), say why. -->

## Gates

- [ ] cargo fmt --all --check
- [ ] cargo clippy --workspace --all-targets -- -D warnings
- [ ] cargo test --workspace
<!-- Windows-touching PRs: make windows-cross (zero warnings) -->

## Test/e2e evidence
