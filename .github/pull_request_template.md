<!-- The rules behind these headings are in AGENTS.md. Delete what does not apply. -->

## What changed and why

<!-- What changed, where, and why. For a cherry-pick from upstream or another fork: which commits, what was ported by hand, what was skipped and why. -->

## Expected

<!-- For a perf change: what the run should show, beside the figures of the run before at the same spot, and the earlier runs in docs/ARCHITECTURE-PERF.md that changed the same thing. -->

## Checked offline

- [ ] `PKG=victory ./build.sh build` builds without warnings
- [ ] `victory-gpu` fails only the known 6, `victory-hle` only the known 5 (AGENTS.md, "Test")
- [ ] Card test passes (`um::tests::pages_move_between_ram_and_card_with_their_bytes`), if page moves or the RADV patch changed
- [ ] `./run.sh shaders` and `./run.sh warm`, if shaders, the translator or Mesa changed; `RADV_BUILD_ID` bumped if `./setup.sh mesa` asked for it

## Measured run

<!-- Run name (play-YYYYMMDD-HHMMSS), go time, and each expected figure beside the run before: fps, frame time against draws, texture_late, page residency, copies of a second and more, gaps over 1.4 s. Say what did not move and where the expectation was wrong. -->

## Record

- [ ] A section in `docs/ARCHITECTURE-PERF.md` for the change and its run
- [ ] If nothing got better: taken out, kept as `docs/tried/<name>.patch`
- [ ] A new switch has a row in `README.md` (and in `run.conf.default` for the `F1` menu)
- [ ] Commits follow Conventional Commits (`type(scope): description`, 72 characters); a change others must act on has `!` and a `BREAKING CHANGE:` footer
- [ ] Claims not measured or read in source are marked `[inference]`
- [ ] Nothing from the game is in the diff (`cargo xtask policy --staged`)
