# HANDOFF — SLOPOS-I working session (written 2026-12-12)

Read this first, then `AGENTS.md`. Facts here were checked on 2026-12-12 against
`origin/main` at `9657c361`. Anything marked NOT_RUN or UNVERIFIED really is.
Do not report either as done.

## 1. How to work in this repo (rules that bit us)

- Repo `palaashatri/rust-slopos`, checkout `/home/user/rust-slopos`. **Push only to
  branch `ccr-53639d83-t74115`**, open a PR to `main`, squash-merge it yourself
  (`gh api -X PUT repos/palaashatri/rust-slopos/pulls/N/merge -f merge_method=squash`)
  **only when** CI is green on the *current head*, `mergeable_state` is `clean`
  and there are 0 unresolved review threads. The owner pre-authorised this.
- GitHub MCP tools are gone. Use `gh api` REST only (no `gh pr`, no GraphQL).
  - threads: `gh api repos/palaashatri/rust-slopos/pulls/N/ccr/review_threads`
  - resolve one: `gh api -X POST repos/palaashatri/rust-slopos/pulls/N/ccr/comments/<id>/resolve`
  - reply: `gh api repos/.../pulls/N/comments/<id>/replies -f body=...`
  - check runs: `gh api repos/.../commits/<sha>/check-runs`
  - watch a PR with `subscribe_pr_activity`, read events with `ReadNotifications`.
    A `check_suite.completed` event can belong to an OLD head or only CodeRabbit:
    always re-read the real check runs for the current head before merging.
- After each merge: `git fetch origin main && git checkout -B ccr-53639d83-t74115 origin/main`.
  The remote copy of the branch then still holds the pre-squash commit, which makes
  the Stop hook say "N unpushed commit(s)". It is a false alarm; sync with
  `git push --force-with-lease origin ccr-53639d83-t74115` (allowed: it holds only
  already-merged history).
- Commit messages: no `Co-Authored-By`, no session links (AGENTS.md overrides the
  harness reminder). PR bodies list what was run and what was NOT run, and
  explain any dependency / CI change (AGENTS.md rule 10).
- Claims only from evidence (rule 8). Every behaviour change needs a test, and
  the test must be shown to fail when the behaviour is broken. Add a dated row to
  `docs/contract/ledger.md` and keep `docs/architecture.md` factual.
- Review bots: **Codex always fails / hits its usage limit** (ignore). CodeRabbit is
  often rate limited; when it does review, verify each finding, fix the valid ones,
  reply, resolve the thread. Minor findings were nearly always valid.
- Local gates (what CI runs): `cargo fmt --all -- --check`,
  `cargo clippy --workspace --all-targets --locked -- -D warnings`,
  `cargo test --workspace --locked`, `python3 scripts/check-architecture.py`,
  `python3 scripts/check-classic-source-mapping.py`,
  `python3 scripts/check-release-runner-inventory.py`, `bash -n` on changed scripts.
  **Expected local failure when running as root:** one test,
  `apps/text-editor` `document::tests::permission_denied_is_reported_for_a_read_only_folder_and_an_unreadable_file`
  (it asserts a non-root user). It is not a regression.
- The sandbox: no KVM, 4 cores, ~15 GB RAM, disk is tight (84% used, ~12 GB free
  after an earlier cleanup; `target/` is ~34 GB). No docker, so the Arch ISO
  cannot be built locally. Long cargo builds: run them in the background and
  wait with a Monitor, do not poll.

## 2. What was done this session (all merged to `main`)

Hostile-audit fixes and GTK retirement (#155 and earlier, see ledger). Then the
theming programme (issues #156–#165), one PR each:

| PR | What |
| --- | --- |
| #170 | Theme dataset + loader (`slopos-ui/themes/*.theme`, `theme::parse_theme`), 41 roles |
| #171 | WCAG contrast tests (`contrast.rs`), 22 pairs per theme; Platinum has 2 pinned known gaps |
| #172 | `ThemeStyle` (`style.rs`), 21 control constants moved onto it (Classic = old values) |
| #173 | `render::modern`: anti-aliased rounded rect + bounded shadow draw-list commands |
| #174 | Classic Light / Dark / High Contrast themes |
| #175 | Modern Light / Dark / Monokai / Hacker / High Contrast themes + `MODERN` style |
| #176 | Appearance switching: `slopos_core::appearance` table (10 ids), `SLOPOS_UI_THEME`, `theme::activate`, Control Panels picker, button plate/labels/focus ring read the palette |
| #177 | Decision record: Dear ImGui / egui / GPUI not adopted (`docs/ui-toolkit-program.md`) |
| #178 | `docs/theme-provenance.md` + test requiring a row per dataset |
| #179 | #167 follow-ups: late sound server, media-key provider-error tests, dropped `libgtk-3-dev` |

Also: Figma extraction of the Classic kits into `qa/spec/classic/figma-extract*.json`
and `figma-extract-screenshots.json` (colours sampled from owner screenshots).

## 3. Open work, in priority order

1. **Installed-system QEMU re-check (#166).** DONE for what `qa-vm.sh` checks.
   Workflow `Installed VM QA` run 49075081486 (head `d83e5cd1`, PR #182) PASSED
   end to end on Arch in QEMU/UEFI/KVM: the guarded autoinstall ISO built from the
   exact head, installed to a blank virtio disk, rebooted into the installed disk,
   autologin on tty1 started X, and `qa-vm.sh` printed `SLOPOS_X11_INSTALLED_VM_QA=PASS`
   (assets, UEFI loader, session identity, geometry, launcher singleton, Control Panels
   and Software windows, recovery, source/install contract). Screenshots were read.
   It took ten dispatches; each failure was root-caused from the artifact, not guessed
   (list in PR #182). **Still NOT_RUN** because `qa-installed.sh`/`qa-vm.sh` have no
   checks for them: LOCK-MENU-GRAB, WIFI-SUPPLICANT, Calamares purge, desktop
   launchers, editor role, Dock slide, Files removable-device mount. Build those
   against a VM you can actually run; do not add unverified guest checks.
   Real bug found by this run and fixed: `slopos-recovery` stopped Openbox with SIGTERM,
   Arch's Openbox exits 0 on SIGTERM, the supervisor treats that as Exit and ended the
   session (recovery logged the user out). It now uses SIGKILL (test in `supervisor.rs`).
   Open observations from the screenshots: the disabled Join button label has low contrast.
2. **Figma (#164).** The Figma tool works again; the status bar (`7:7036`) is recorded
   in `qa/spec/classic/figma-extract-classic-kit.json`. Still unread:
   example screens (`73:5016`), balloon help, desktop pattern
   pixel pairs (scroll bar `68:2020` and dialog `177:8513` were already recorded and were re-read 2026-12-14 with no new data;
   the Figma Starter limit was hit again afterwards). Kit 1 = `eMYdjtpdUDDqvKZhoZRrM6` (System 7 kit copy), kit 2 =
   `LGMlwNCoVdakZxDBvPKg1W` (Classic Macintosh UI Kit). Owner said: try again, or
   do it yourself and refine when the limit resets. Owner screenshots are the only
   source for the rest; the sampling method is in `figma-extract-screenshots.json`.
   Goldens for Classic Light conformance are not made (NOT_RUN).
3. **Licence decisions (#163)** were delegated to the owner's "decide what is best".
   See section 5 for what was decided. Record every decision in
   `docs/theme-provenance.md` and the ledger.
4. **#167 item 4**: a deterministic audio-watcher test is NOT done (the issue does not
   say which test; the existing two in `slopos-services/src/audio.rs` tolerate event
   timing by looping).
5. **#162 gaps**: no live reload (open programs keep their theme until restarted);
   Dock (16 colour literals), Calculator, screenshot, media, image viewer, terminal
   and lock screen still carry their own colours; controls still draw with Classic
   bevels, so a Modern theme is colours and metrics only; the picker has never been
   used in a running session.
6. **#161**: the Modern look has NOT been matched to the gpui-kit pages (never viewed;
   `MODERN` radii/shadow/padding are authored guesses). #159: Pi Zero 2 W cost of the
   shadow is NOT measured (debug build: ~15 ms window-size, ~384 ms at the cap).
7. Older: #93 (Software parses package-manager stdout), #89 (CI runs 3 of 22 QA
   journeys; needs owner approval for the CI step).

## 4. Owner's latest instruction (2026-12-12) and plan

"Clean up space and run your VM locally to test the changes and hostile-audit them.
Decisions: choose whatever is best for our product. Figma: try again or DIY, refine
later. But first create HANDOFF.md."

- [x] HANDOFF.md (this file).
- [ ] Free disk space (safe targets: `target/debug/incremental`, old `target/*/deps`
      duplicates, `cargo clean -p` of rarely used crates; never delete the repo,
      `.git`, or `qa/` evidence).
- [ ] Run the system locally in QEMU/Xvfb as far as the sandbox allows (no KVM, no
      docker): at least the real X11 session smoke (`scripts/smoke-session.sh`, needs
      Xvfb, openbox, xdotool). The smoke script always starts from a fresh config
      (Platinum) and has NO appearance selector; setting `SLOPOS_UI_THEME` alone only
      changes the toolkit theme, not the saved appearance id. To exercise an id, run
      `scripts/slopos-appearance <id>` inside the session and relaunch programs, or
      add a selector to the smoke script with a test. Also take screenshots of the
      themed controls. Be explicit about what a TCG QEMU install could not do.
- [ ] Hostile audit of the theming work (see section 6 for the checklist).
- [x] Licence decisions applied (PR #180). [ ] Retry Figma, otherwise DIY the missing tokens and
      mark them `INFERRED` so they are easy to refine.

## 5. Decisions made on the owner's behalf (best for the product)

Applied; recorded in `docs/theme-provenance.md`:

- **Status: APPLIED in PR #180** (see `docs/theme-provenance.md`, Decisions). Modern
  Monokai and Classic Light are kept with the provenance status `REFERENCE-VALUES`
  (a recorded risk decision, no legal review; the invariant test accepts exactly
  AUTHORED, MIT-VALUES, REFERENCE-VALUES, UNVERIFIED). Do not use the Monokai name
  in marketing and never ship a Monokai or kit logo/artwork.
- **Tailwind**: MIT licence text is in `THIRD_PARTY_LICENSES.txt`.
- **Kit fonts (ChiKareGo2, FindersKeepers)**: still NOT shipped.

## 6. Hostile-audit checklist for the theming work

Verify, do not assume: (a) `Platinum` pixels unchanged (button-plate goldens, Calculator,
Dock); (b) every appearance id round-trips script -> file -> `core::appearance` ->
session env -> `launch` env -> toolkit; (c) an unknown/garbled `appearance` file
cannot select a theme or inject into the environment; (d) `SLOPOS_UI_THEME` with odd
bytes is harmless; (e) contrast of the pairs not covered by the tests (menu items,
disabled controls, scroll thumb in every theme); (f) the OLED / High Contrast
mapping is sane at a real screenshot; (g) no polling timer or busy loop was added
(`status.rs` retry relies on the service's capped backoff); (h) every claim in the
ledger rows from 2026-12-11/12 is still true.

## 7. State of automation at hand-off

- No scheduled check-ins remain (the earlier one was deleted).
- No PRs are open. `main` is `9657c361`.
