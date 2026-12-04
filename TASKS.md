# TASKS

- [x] Confirm W32Time has no NTS support; vet existing Windows NTS clients (rejected: unlicensed, tiny, unreviewed).
- [x] Build client on ntp-proto 1.9.0 (ntpd-rs); confirm it builds on Windows.
- [x] Dry run against 5 public NTS servers: all authenticated, all agree; offset matches w32tm stripchart (-0.844 s, 2026-11-12).
- [x] Unit tests for the agreement logic (5 passing).
- [x] --apply without privilege fails closed.
- [x] install.ps1 on the dev machine: first run stepped -0.847 s (measured -0.847 s); W32Time NoSync, STS off, tasks disabled.
- [x] Slew direction was inverted in the first build (requested -0.000235 s, measured +0.000229 s). `--slew-test`: adjustment inc+5000 gave -5.0 ms over 10 s, inc-5000 gave +5.0 ms. Fixed in `adjustment_for`; misses of over 50% now step the remainder.
- [x] After the fix: scheduled slews match (-2.381 ms requested / -2.381 ms measured; -0.186 / -0.186); NIST within 1 ms.
- [x] Public repo prep: MIT OR Apache-2.0, THIRD-PARTY.md, CI + attested release workflow, install.ps1 works from a release zip or a source checkout, -DryRun/-Servers/-IntervalMinutes.
- [x] CI green on windows-latest, including a live dry run (5/5 servers agree on the runner). v0.1.0 released 2026-11-12; downloaded zip matches SHA256SUMS, and `gh attestation verify` passes (built by ci.yml @ v0.1.0 from a0e83d7).
- [x] ~~Test install.ps1 under Windows PowerShell 5.1.~~ Done in CI from PR #3 on; the scripts were removed in 0.3.0 (the program installs itself).
- [ ] Reports from other Windows builds (only Windows 11 26200 tested).
- [x] Review of the hardening pull request (number 1), 2026-11-13. Fixed, each with a test that fails on ee536e2: the selector panic Codex reported (inverted or non-finite interval; not reachable from the network with ntp-proto 1.9.0, which parses root delay and dispersion as unsigned), a forged unauthenticated NTS NAK ending a sample, and an ICMP port-unreachable (WSAECONNRESET) ending a sample.
- [x] Same review: uninstall.ps1 now checks the data directory and validates the backup before applying it; install.ps1 checks every existing file in both directories, and again after creating and protecting them (a file planted in a new %ProgramData% folder before its ACL was set went unnoticed); `--slew-test` writes beside the executable instead of a fixed %ProgramData% path; `--log` and `--slew-test` refuse symbolic links; workflow actions pinned to commits.
- [x] Installer tests under Windows PowerShell 5.1 and PowerShell 7 on the dev machine, unelevated: 60 mocked and 18 real-filesystem assertions each. The real installation's directories and backup pass the new checks read-only.
- [x] ~~Not yet run anywhere: the elevated section of tests/install-security.Filesystem.Tests.ps1 (creates a protected directory and reads its ACL back) and the symbolic-link assertions of the output-file test. Both need elevation; CI runners have it, so the first CI run after pushing is the check.~~ Ran elevated in CI from PR #3 on; the scripts were removed in 0.3.0.
- [x] ~~Not yet run anywhere: the rewritten install.ps1 and uninstall.ps1 end to end (elevated install, reinstall over the existing installation, uninstall), and `--apply` / `--slew-test` with the new build. An install-then-uninstall job on a CI runner would cover this without touching a real machine.~~ Ran elevated in CI from PR #3 on; the scripts were removed in 0.3.0.
- [ ] The SYSTEM task could run with fewer rights (LocalService holds SeSystemtimePrivilege, as W32Time does). Needs an elevated install to test.
