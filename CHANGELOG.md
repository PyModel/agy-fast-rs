# Changelog

All notable changes to `agy-fast-rs` are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.19.1](https://github.com/PyModel/agy-fast-rs/compare/v0.19.0...v0.19.1) (2027-01-01)


### Bug Fixes

* **swarm:** keep an exclusion whose need is unclear ([943156f](https://github.com/PyModel/agy-fast-rs/commit/943156f8ad5eed3504abedc40db4f027f4000740)) by @elkaix
* **swarm:** keep an exclusion whose need is unclear ([1179c62](https://github.com/PyModel/agy-fast-rs/commit/1179c62e600a039349956b8ec2111c634f0a7ff0)) by @elkaix
* **swarm:** read every boolean that Git accepts ([e343f5d](https://github.com/PyModel/agy-fast-rs/commit/e343f5de42f989f665e9cd5d4860f5e2032a76ef)) by @elkaix


### Code Refactoring

* **swarm:** let Git read the settings of a separate Git folder ([1ec0651](https://github.com/PyModel/agy-fast-rs/commit/1ec06513c40deac1d82d39b18fbb7b3dad5e7d17)) by @elkaix

## [0.19.0](https://github.com/PyModel/agy-fast-rs/compare/v0.18.0...v0.19.0) (2027-01-01)


### ⚠ BREAKING CHANGES

* **swarm:** swarmRules now controls the note in the assignments of swarm workers and is on by default. To turn it off, run agy-fast config --swarm-rules off.
* **dashboard:** agy-fast dashboard --export no longer replaces an existing file. It exits with code 1 and keeps the file. If a script exports to the same path each time, add --force.

### Features

* **swarm:** give new swarm workers the CLI commands in their assignment ([df76288](https://github.com/PyModel/agy-fast-rs/commit/df7628808cb3b2bd2e31fbc7ce00e93758d5bed8)) by @elkaix


### Bug Fixes

* **dashboard:** export to exFAT and FAT volumes, and reject a folder ([97262e1](https://github.com/PyModel/agy-fast-rs/commit/97262e1191b98314d7c001dcc99de23b3fbb01c3)) by @elkaix
* **dashboard:** keep an existing file on export ([a44fdf9](https://github.com/PyModel/agy-fast-rs/commit/a44fdf91b17b4e3928b34dcefd31d236087f71cb)) by @elkaix
* **plugin:** make the suggested prompts fit the token-dashboard skill ([6015a45](https://github.com/PyModel/agy-fast-rs/commit/6015a45e4fb88fdc263fc0d9036aeac706086ae3)) by @elkaix
* **plugin:** make the suggested prompts fit the token-dashboard skill ([f2c6ade](https://github.com/PyModel/agy-fast-rs/commit/f2c6ade1cb4cfe8e6588ef024a271daf77c31e92)) by @elkaix
* **plugin:** suggest no dashboard export ([79c7ed3](https://github.com/PyModel/agy-fast-rs/commit/79c7ed3f54fbb509f2ff752b7b32e9c9c97a4078)) by @elkaix
* **swarm:** ask Git after the locks and keep unclear old records ([48e7a0f](https://github.com/PyModel/agy-fast-rs/commit/48e7a0f8306da8c6203a76611b9857525b7e4e89)) by @elkaix
* **swarm:** leave a hooks.json that Git tracks as it is ([70ebed1](https://github.com/PyModel/agy-fast-rs/commit/70ebed1515a47e4aef4ec70a174954fe318d9cbe)) by @elkaix
* **swarm:** release old records whose file is already gone ([4c54642](https://github.com/PyModel/agy-fast-rs/commit/4c54642dbd0d50b5564c82bc7c1023950dbaaa5d)) by @elkaix

## [0.18.0](https://github.com/PyModel/agy-fast-rs/compare/v0.17.0...v0.18.0) (2026-12-31)


### Bug Fixes

* **doctor:** name the action that helps with telemetry of another version ([54688e8](https://github.com/PyModel/agy-fast-rs/commit/54688e823754fd89144d8fe50b3deb3bb9942d56)) by @elkaix
* **installer:** keep agy from loading the staged plugin as a second server ([5f76ff4](https://github.com/PyModel/agy-fast-rs/commit/5f76ff49a8f898b6d2401a6e29bd1a977bfe995b)) by @elkaix
* **scripts:** count every form of an agy-fast call in the trial ([051c204](https://github.com/PyModel/agy-fast-rs/commit/051c204c3e9d188f1b33696e748753651c9b7db6)) by @elkaix
* **scripts:** count only tool runs and skip replaced transcripts in the trial ([96351fd](https://github.com/PyModel/agy-fast-rs/commit/96351fda07ee0e31e3c1076fdf8550c6c299ff2d)) by @elkaix
* **scripts:** ignore heredoc text and damaged offsets in the trial ([da08b0a](https://github.com/PyModel/agy-fast-rs/commit/da08b0a16a6fa33f6b54126a07f3a76a6dbcd2b6)) by @elkaix
* **scripts:** match the plugin's call identity rules in the trial ([86ffdd9](https://github.com/PyModel/agy-fast-rs/commit/86ffdd9e70001dff0334180fefe27dc5db1a6db1)) by @elkaix
* **search:** take the pattern of a glob query from glob when it has none ([4edfe32](https://github.com/PyModel/agy-fast-rs/commit/4edfe32ac13aee810fbdfaf6ad4b67db5b80f342)) by @elkaix


### Documentation

* correct the token limits of the large-context notice ([fe5b562](https://github.com/PyModel/agy-fast-rs/commit/fe5b5620ad465fdc5ee5bafc7dceccfad87419be)) by @elkaix
* correct the token limits of the large-context notice ([99819fb](https://github.com/PyModel/agy-fast-rs/commit/99819fb4fbc28ab31bf3d02337dd6a08ee5f6536)) by @elkaix

## [0.17.0](https://github.com/PyModel/agy-fast-rs/compare/v0.16.0...v0.17.0) (2026-12-31)


### Bug Fixes

* **gitignore:** read the global git config each time on Windows ([04af7e9](https://github.com/PyModel/agy-fast-rs/commit/04af7e9898fa446b62e6e4f146516a4788d81848)) by @elkaix
* **installer:** keep the plugin when GEMINI_HOME is another path of the main home ([#125](https://github.com/PyModel/agy-fast-rs/issues/125)) ([8f0f2d1](https://github.com/PyModel/agy-fast-rs/commit/8f0f2d15184bc475dd65c3da1aaf6adfeb39e7a1)) by @elkaix
* **swarm-rules:** keep a pending exclusion when its turn is lost ([e600ee6](https://github.com/PyModel/agy-fast-rs/commit/e600ee67aafb81c0fc4f01b129f0f38543ae5a9f)) by @elkaix
* **swarm-rules:** keep and show the user's own GEMINI.md ([#127](https://github.com/PyModel/agy-fast-rs/issues/127)) ([e121882](https://github.com/PyModel/agy-fast-rs/commit/e12188272b6acfff1a47a7052165ace6660294cc)) by @elkaix
* **swarm-rules:** keep other sessions out when only the lock file is deleted ([#124](https://github.com/PyModel/agy-fast-rs/issues/124)) ([59cebc3](https://github.com/PyModel/agy-fast-rs/commit/59cebc3ee37943a15b419492042706c6b6b00b03)) by @elkaix
* **telemetry:** keep recording after a failure and stop on opt-out ([#128](https://github.com/PyModel/agy-fast-rs/issues/128)) ([cabd070](https://github.com/PyModel/agy-fast-rs/commit/cabd070dc785bfeca9c6b6dc2acffe3ce6ae4752)) by @elkaix
* **updater:** keep one lock holder after the cache directory is deleted ([feb48e9](https://github.com/PyModel/agy-fast-rs/commit/feb48e96e659f20d7ea5ec09036bea4045b9f262)) by @elkaix

## [0.16.0](https://github.com/PyModel/agy-fast-rs/compare/v0.15.0...v0.16.0) (2026-12-31)


### ⚠ BREAKING CHANGES

* **dashboard:** `agy-fast dashboard --json`, `--help` and `--export` now exit 0 when a downstream reader closes the pipe early. If stdout reports another error, the command exits 1. If your script needs a complete JSON report, capture the full output before filtering it. ([#120](https://github.com/PyModel/agy-fast-rs/pull/120))

### Bug Fixes

* **audit:** resolve UTF-8/locking bugs, hot-path bottlenecks, and CI drift ([#121](https://github.com/PyModel/agy-fast-rs/issues/121)) ([1307a0b](https://github.com/PyModel/agy-fast-rs/commit/1307a0b177a8a5863803e10cd14f345ad04e4911)) by @elkaix
* **dashboard:** exit cleanly when stdout readers close early ([#120](https://github.com/PyModel/agy-fast-rs/issues/120)) ([7f68214](https://github.com/PyModel/agy-fast-rs/commit/7f68214524ba44967a36ce7108b36e371c4969e2)) by @elkaix
* **routing:** guide lazy reads and account for host failures ([#118](https://github.com/PyModel/agy-fast-rs/issues/118)) ([15a8ff8](https://github.com/PyModel/agy-fast-rs/commit/15a8ff80b2fc93c67c544cd8356f2897b0c43db1)) by @elkaix

## [0.15.0](https://github.com/PyModel/agy-fast-rs/compare/v0.14.0...v0.15.0) (2026-12-30)


### ⚠ BREAKING CHANGES

* **updater:** Background updates now default to `auto`. Run `agy-fast config --auto-update notify` for notices only or `agy-fast config --auto-update off` to disable background checks. Unset `AGY_FAST_AUTO_UPDATE` in the updater’s environment so the saved setting takes effect. On the release channel, an update can replace a clean global plugin clone with a native bundle. Keep development work in a separate clone. If `agy-fast doctor` exits 1 because the global `mcp_config.json` disables `agy-fast_fast`, remove `"disabled": true` from that server entry to enable it and start a new session. ([#110](https://github.com/PyModel/agy-fast-rs/pull/110))
* **telemetry:** hook_attribution now sets ok=true on unknown outcomes (forward readers remain compatible with legacy unknown+ok:false rows), and --cli search expands repeated --path flags while rejecting empty --path values.
* **build:** Building from source now requires Rust 1.101.0 or newer (up from 1.88.0).

### Features

* **build:** adopt Rust 1.101.0, #[optimize], and trim-paths ([#112](https://github.com/PyModel/agy-fast-rs/issues/112)) ([84ce7ca](https://github.com/PyModel/agy-fast-rs/commit/84ce7caec48d9f917d8e1bffee5a7b2b99056291)) by @elkaix
* **updater:** default auto-update, convert clean clones, guard doctor ([#110](https://github.com/PyModel/agy-fast-rs/issues/110)) ([7419003](https://github.com/PyModel/agy-fast-rs/commit/74190034ccff0742d548e17a83860e058351450b)) by @elkaix


### Bug Fixes

* **telemetry:** cut spills, speed cache/hooks, fix attribution ([#111](https://github.com/PyModel/agy-fast-rs/issues/111)) ([4393ece](https://github.com/PyModel/agy-fast-rs/commit/4393ecec417810499ff690b52c829a49a103cf79)) by @elkaix

## [0.14.0](https://github.com/PyModel/agy-fast-rs/compare/v0.13.0...v0.14.0) (2026-12-29)


### ⚠ BREAKING CHANGES

* **telemetry:** Check the exit status of `config`, `uninstall`, and `install` or `update` with `--swarm-rules off`. They exit 1 when Swarm cleanup is incomplete. `config`, `install` and `update` save the setting first. The message names each path and its cause. With `config --json`, read it in `swarmRulesCleanupNote`. `telemetry prune --legacy` removes records of older schemas for good. Stop or reload MCP servers from before the update before you run it. Summary JSON keeps sources with read errors. Connection markers dated more than 30 seconds ahead count as read errors. ([#106](https://github.com/PyModel/agy-fast-rs/pull/106))

### Bug Fixes

* **telemetry:** harden telemetry diagnostics, compaction, and cache state ([#106](https://github.com/PyModel/agy-fast-rs/issues/106)) ([249eabc](https://github.com/PyModel/agy-fast-rs/commit/249eabce2d793755ecad94618a16d77ee8230302)) by @elkaix

## [0.13.0](https://github.com/PyModel/agy-fast-rs/compare/v0.12.2...v0.13.0) (2026-12-28)


### ⚠ BREAKING CHANGES

* **telemetry:** Check the exit status before using a count. With incomplete coverage, `summary`, `errors`, `tail`, `slow` and `export` exit 1 and warn on stderr. Output can include records from readable stores. Check `summary.coverage` in summary JSON or `coverage` in errors JSON. ([#102](https://github.com/PyModel/agy-fast-rs/pull/102))
* **telemetry:** Readers accept only schema 3. Older records share the same files and remain subject to rotation and pruning. They count toward `unsupportedLines`. Back up the store to keep its history. For a fresh store, set `AGY_FAST_TELEMETRY_DIR` on both writers and readers. ([#100](https://github.com/PyModel/agy-fast-rs/pull/100))
* **checks:** On Windows, a temporary script failure before launch has no process exit code. Commands containing NUL fail before execution or file changes. Invalid prune arguments and incomplete removals return a nonzero status. ([#98](https://github.com/PyModel/agy-fast-rs/pull/98))

### Bug Fixes

* **ci:** harden workflow guards and add CodeRabbit config ([#101](https://github.com/PyModel/agy-fast-rs/issues/101)) ([78707dc](https://github.com/PyModel/agy-fast-rs/commit/78707dc29afd654b50499367d74b8448f1924738)) by @elkaix
* **release:** verify upgrade guidance before publishing ([#103](https://github.com/PyModel/agy-fast-rs/issues/103)) ([c1afc08](https://github.com/PyModel/agy-fast-rs/commit/c1afc08310e4a39c74f05d0d8b7c3da3f04b8312)) by @elkaix
* **telemetry:** count usable results and guard store operations ([#98](https://github.com/PyModel/agy-fast-rs/issues/98)) ([d262865](https://github.com/PyModel/agy-fast-rs/commit/d262865eb4d2763f4038b7aef3d32427c66068b3)) by @elkaix
* **telemetry:** enforce strict telemetry schema without legacy shims ([#100](https://github.com/PyModel/agy-fast-rs/issues/100)) ([5544fae](https://github.com/PyModel/agy-fast-rs/commit/5544fae0cbe6fc3c68fdf75a6debb18db2080c7d)) by @elkaix
* **telemetry:** report incomplete stores and session coverage ([#102](https://github.com/PyModel/agy-fast-rs/issues/102)) ([4ff60e2](https://github.com/PyModel/agy-fast-rs/commit/4ff60e25f1c4ab44a4f74fc2ece504874a2ba4eb)) by @elkaix

## [0.12.2](https://github.com/PyModel/agy-fast-rs/compare/v0.12.1...v0.12.2) (2026-12-26)


### Bug Fixes

* search large files, hold prompt-changing updates, and correct telemetry ([#96](https://github.com/PyModel/agy-fast-rs/issues/96)) ([c50d5c7](https://github.com/PyModel/agy-fast-rs/commit/c50d5c7012da132831a27d6ed83d14a3f2270661)) by @elkaix

## [0.12.1](https://github.com/PyModel/agy-fast-rs/compare/v0.12.0...v0.12.1) (2026-12-26)


### Bug Fixes

* **dashboard:** stop rolling cache thrashing, share sessions, and harden attribution ([#93](https://github.com/PyModel/agy-fast-rs/issues/93)) ([2b86809](https://github.com/PyModel/agy-fast-rs/commit/2b86809760197ec3c69e8195ff0362c31a93c5bd)) by @elkaix
* incremental dashboard caching, search fit, glob depth, and hook cwd ([#94](https://github.com/PyModel/agy-fast-rs/issues/94)) ([0df18ca](https://github.com/PyModel/agy-fast-rs/commit/0df18ca09d400a56ad98a2c32065023ccbce0e12)) by @elkaix

## [0.12.0](https://github.com/PyModel/agy-fast-rs/compare/v0.11.0...v0.12.0) (2026-12-25)


### ⚠ BREAKING CHANGES

* **attribution:** track model, effort, orchestrator, and spawn trees ([#92](https://github.com/PyModel/agy-fast-rs/issues/92))
* **dashboard:** add issue reporting from diagnostics errors ([#90](https://github.com/PyModel/agy-fast-rs/issues/90))
* **runtime:** resolve live telemetry, hook, SSE, and shutdown defects ([#88](https://github.com/PyModel/agy-fast-rs/issues/88))

### Features

* **attribution:** track model, effort, orchestrator, and spawn trees ([#92](https://github.com/PyModel/agy-fast-rs/issues/92)) ([e32bf47](https://github.com/PyModel/agy-fast-rs/commit/e32bf4765889eb56a2e9d1086e6b444020b1de03)) by @elkaix
* **dashboard:** add issue reporting from diagnostics errors ([#90](https://github.com/PyModel/agy-fast-rs/issues/90)) ([f42f9a5](https://github.com/PyModel/agy-fast-rs/commit/f42f9a58f1180989ef571835dd9b718a58f00efc)) by @elkaix
* **dashboard:** clear old errors and collapse the sidebar ([#87](https://github.com/PyModel/agy-fast-rs/issues/87)) ([8aead98](https://github.com/PyModel/agy-fast-rs/commit/8aead98207f05661d2ee4d81859d1e9ff060b1ac)) by @elkaix


### Bug Fixes

* **installer:** bundle pure-Markdown plugin overview README ([#91](https://github.com/PyModel/agy-fast-rs/issues/91)) ([1ef0af9](https://github.com/PyModel/agy-fast-rs/commit/1ef0af99cb4e43a33fabbe47e45a3459a3686a50)) by @elkaix
* **runtime:** resolve live telemetry, hook, SSE, and shutdown defects ([#88](https://github.com/PyModel/agy-fast-rs/issues/88)) ([93b44e4](https://github.com/PyModel/agy-fast-rs/commit/93b44e49cb059dbd0490993e6cfa0ce3b582301d)) by @elkaix

## [0.11.0](https://github.com/PyModel/agy-fast-rs/compare/v0.10.1...v0.11.0) (2026-12-24)


### ⚠ BREAKING CHANGES

* **read-slices:** add QUBO token-budgeted context packing ([#83](https://github.com/PyModel/agy-fast-rs/issues/83))
* **search:** add pure-Rust CSR call graph and impact analysis ([#82](https://github.com/PyModel/agy-fast-rs/issues/82))
* **search:** add pure-Rust code-aware BM25 search and RRF ([#81](https://github.com/PyModel/agy-fast-rs/issues/81))
* **read-slices:** add delta-aware session tracking ([#80](https://github.com/PyModel/agy-fast-rs/issues/80))
* **cli:** reject missing Windows stdout before recording delivery
* **read-slices:** commit delta history only after delivery

### Features

* **read-slices:** add delta-aware session tracking ([e190e5b](https://github.com/PyModel/agy-fast-rs/commit/e190e5bb2374598376b9bfa73f842263cb0ea650)) by @elkaix
* **read-slices:** add delta-aware session tracking ([#80](https://github.com/PyModel/agy-fast-rs/issues/80)) ([617bce1](https://github.com/PyModel/agy-fast-rs/commit/617bce18af5a294b81dea92aa6239044807e00dc)) by @elkaix
* **read-slices:** add QUBO token-budgeted context packing ([5e8cf4a](https://github.com/PyModel/agy-fast-rs/commit/5e8cf4a807a830a7199a9a1cce0670f6c57cc5c1)) by @elkaix
* **read-slices:** add QUBO token-budgeted context packing ([#83](https://github.com/PyModel/agy-fast-rs/issues/83)) ([515efde](https://github.com/PyModel/agy-fast-rs/commit/515efdebeb7bc655403299764a3dc8b1808207ce)) by @elkaix
* **runtime:** harden hooks, spills, caches, and telemetry diagnostics ([#78](https://github.com/PyModel/agy-fast-rs/issues/78)) ([cfa90b1](https://github.com/PyModel/agy-fast-rs/commit/cfa90b13f21655ce0769e1af75174de1dd829eba)) by @elkaix
* **search:** add dedup and noisy-path grouping to batch_search ([2850005](https://github.com/PyModel/agy-fast-rs/commit/2850005c4ef552e2d762781ed5295dd1b3efe880)) by @elkaix
* **search:** add dedup and noisy-path grouping to batch_search ([42e51e1](https://github.com/PyModel/agy-fast-rs/commit/42e51e133d27987d0129f2596177486dae10bbd1)) by @elkaix
* **search:** add dedup and noisy-path grouping to batch_search ([#79](https://github.com/PyModel/agy-fast-rs/issues/79)) ([2850005](https://github.com/PyModel/agy-fast-rs/commit/2850005c4ef552e2d762781ed5295dd1b3efe880)) by @elkaix
* **search:** add pure-Rust code-aware BM25 search and RRF ([4703288](https://github.com/PyModel/agy-fast-rs/commit/470328880311cadde8678c96026b5e71542e1ebf)) by @elkaix
* **search:** add pure-Rust code-aware BM25 search and RRF ([#81](https://github.com/PyModel/agy-fast-rs/issues/81)) ([a156d7d](https://github.com/PyModel/agy-fast-rs/commit/a156d7d5d1acd4d594505a2eace76b098f70f4fe)) by @elkaix
* **search:** add pure-Rust CSR call graph and impact analysis ([a3e3283](https://github.com/PyModel/agy-fast-rs/commit/a3e3283874887fda18533f9412a3d4270fd87157)) by @elkaix
* **search:** add pure-Rust CSR call graph and impact analysis ([#82](https://github.com/PyModel/agy-fast-rs/issues/82)) ([32add83](https://github.com/PyModel/agy-fast-rs/commit/32add83a1d6758abcb5382e914c69028240ad40e)) by @elkaix


### Bug Fixes

* **ci:** isolate pending runs for stacked pull requests ([fd1abfa](https://github.com/PyModel/agy-fast-rs/commit/fd1abfa1f3ede5b9a7343170a0025ad818d3c9b7)) by @elkaix
* **ci:** preserve manual rerun cancellation outside main ([4f02b24](https://github.com/PyModel/agy-fast-rs/commit/4f02b2450678a337269ce728fe9ae3aca932b181)) by @elkaix
* **ci:** prevent stacked PR concurrency self-cancellation ([55d1a19](https://github.com/PyModel/agy-fast-rs/commit/55d1a19d7ecddc77982c04532eddbc68f9fa675f)) by @elkaix
* **ci:** prevent stacked PR concurrency self-cancellation ([#84](https://github.com/PyModel/agy-fast-rs/issues/84)) ([68be2a3](https://github.com/PyModel/agy-fast-rs/commit/68be2a39b8c369f9febdf2f1663182937cafc29f)) by @elkaix
* **cli:** reject missing Windows stdout before recording delivery ([ba32a2e](https://github.com/PyModel/agy-fast-rs/commit/ba32a2e7532f6383bbce48931cb0bbc1e219cd65)) by @elkaix
* **read-slices:** bound pack output and verify indexed source identity ([2ff3621](https://github.com/PyModel/agy-fast-rs/commit/2ff36213d29bfc9b17819010ff07dc5c804013af)) by @elkaix
* **read-slices:** commit delta history only after delivery ([a87996b](https://github.com/PyModel/agy-fast-rs/commit/a87996bfb10742f39e9d6efd16e1bc79754cd065)) by @elkaix
* **read-slices:** distinguish filtered snippets from empty searches ([0b3c845](https://github.com/PyModel/agy-fast-rs/commit/0b3c84593275589593f45820a3a90073423426f5)) by @elkaix
* **read-slices:** preserve literal paths in context packs ([c62cbbd](https://github.com/PyModel/agy-fast-rs/commit/c62cbbd1422be03649c2bddf8ecae65f20137df3)) by @elkaix
* **read-slices:** preserve reusable paths for follow-up edits ([8597d93](https://github.com/PyModel/agy-fast-rs/commit/8597d934109981bb56cd6826e52aff4aa49e9720)) by @elkaix
* **read-slices:** reject ambiguous trailing spaces in pack paths ([bfca3c0](https://github.com/PyModel/agy-fast-rs/commit/bfca3c0a9b757c0bddea14d16660cfb0cb50e900)) by @elkaix
* **read-slices:** report partial scans and honor delivered spans ([50c5f9f](https://github.com/PyModel/agy-fast-rs/commit/50c5f9f726f610fc5c9823b4860c4caf3dbb0099)) by @elkaix
* **search:** address bm25 review findings for ranking, cache, and limits ([1025670](https://github.com/PyModel/agy-fast-rs/commit/1025670f4823e8b28725b8c3a6ddf8fae01c85d7)) by @elkaix
* **search:** align staged impact with the index and flag partial graphs ([fcfba1d](https://github.com/PyModel/agy-fast-rs/commit/fcfba1db7ecf9c2f5177513f7f54da747b28d491)) by @elkaix
* **search:** bound BM25 corpus admission and worker wait time ([1761580](https://github.com/PyModel/agy-fast-rs/commit/1761580e66cfe22eb5307b695532681c8907221e)) by @elkaix
* **search:** bound graph assembly and preserve staged blob bytes ([19079ec](https://github.com/PyModel/agy-fast-rs/commit/19079ecfac1a4a75f7b522ad9f528703b1cedc06)) by @elkaix
* **search:** count decorated declaration tokens once in BM25 ([624a382](https://github.com/PyModel/agy-fast-rs/commit/624a382f8eb4aad1e44845bf0d4ab9cee0e073ea)) by @elkaix
* **search:** cover gd/hash exts, PHP ?&gt; close, and dedup deadline ([4dca915](https://github.com/PyModel/agy-fast-rs/commit/4dca91537625dfce63b49e354e1b15149452a1fd)) by @elkaix
* **search:** handle index-only and quoted Git paths in impact queries ([0955a1e](https://github.com/PyModel/agy-fast-rs/commit/0955a1e3ed6cd9a394c20c52400bb3cfcaf0e230)) by @elkaix
* **search:** handle shebangs, YAML markers, PHP mode, and DTDs ([626d0d1](https://github.com/PyModel/agy-fast-rs/commit/626d0d1a54bed3f8779df053a363d8c1782f631e)) by @elkaix
* **search:** harden dedup header, suffix, context, and budget bounds ([572ea91](https://github.com/PyModel/agy-fast-rs/commit/572ea91ce5eb0563ae48078d263093d853b4ab85)) by @elkaix
* **search:** keep BM25 scan warnings when no result fits ([131d045](https://github.com/PyModel/agy-fast-rs/commit/131d0458efd8dfa618207d806b95f020923be994)) by @elkaix
* **search:** keep distinct repetitive BM25 matches during dedup ([66e01c2](https://github.com/PyModel/agy-fast-rs/commit/66e01c2e569f736236105a5bbda367dee3616958)) by @elkaix
* **search:** make generated header check path-aware for XML, PHP, CSS ([bacded1](https://github.com/PyModel/agy-fast-rs/commit/bacded1f938fb45afa6aa080560e6a7854667118)) by @elkaix
* **search:** preserve exact paths and Rust names in impact reports ([8dfaa66](https://github.com/PyModel/agy-fast-rs/commit/8dfaa66bd082517e3c54e21207667e6822abb013)) by @elkaix
* **search:** recheck file access before serving cached BM25 results ([d4c55ca](https://github.com/PyModel/agy-fast-rs/commit/d4c55ca3b483b6196e0f48b6c674e43f756f1937)) by @elkaix
* **search:** scope named impact and resolve Rust import contracts ([bff4fb8](https://github.com/PyModel/agy-fast-rs/commit/bff4fb8f25a5af10c897b2117b32ecf8cbabaebb)) by @elkaix
* **search:** validate graph hints and bound changed-code analysis ([4c6bb19](https://github.com/PyModel/agy-fast-rs/commit/4c6bb19f0325ba49cb34dc8c8e9fb6b822a1f5ba)) by @elkaix


### Documentation

* add a verify skill and a review guide ([6562c47](https://github.com/PyModel/agy-fast-rs/commit/6562c4732d83b508e551d744e20536bab66831d4)) by @elkaix
* refresh measured binary and outline sizes for context packing ([767b39a](https://github.com/PyModel/agy-fast-rs/commit/767b39a6625f97dce673220949032ee8dbd88ac8)) by @elkaix
* refresh measured binary size after impact fixes ([51f63bc](https://github.com/PyModel/agy-fast-rs/commit/51f63bc6c7184aab4f5e621e0e32bb4b6c09ecb6)) by @elkaix
* refresh measured context pack binary size ([6eab6b4](https://github.com/PyModel/agy-fast-rs/commit/6eab6b484a39d803eeb2354bec68a972d687f22d)) by @elkaix
* say in check.sh what only CI covers ([4e9db16](https://github.com/PyModel/agy-fast-rs/commit/4e9db16c0a4e2aef2c49c50dbfd060c0af1b635b)) by @elkaix

## [0.10.1](https://github.com/PyModel/agy-fast-rs/compare/v0.10.0...v0.10.1) (2026-12-23)


### Bug Fixes

* **ci:** accept a release that appears during the install test ([#76](https://github.com/PyModel/agy-fast-rs/issues/76)) ([e396229](https://github.com/PyModel/agy-fast-rs/commit/e3962292006c2f8d3d3996568a79383929eabfb4)) by @elkaix
* **updater:** update the plugin after a Homebrew upgrade ([#75](https://github.com/PyModel/agy-fast-rs/issues/75)) ([323cd44](https://github.com/PyModel/agy-fast-rs/commit/323cd44cd107f183bd4be8e1ead1d439b9618bd8)) by @elkaix

## [0.10.0](https://github.com/PyModel/agy-fast-rs/compare/v0.9.3...v0.10.0) (2026-12-23)


### Features

* **hook:** suggest /compact for large contexts and redact more secrets ([#71](https://github.com/PyModel/agy-fast-rs/issues/71)) ([5e28d62](https://github.com/PyModel/agy-fast-rs/commit/5e28d62043d64db46209562ea6a552a625c65dba)) by @elkaix


### Bug Fixes

* **ci:** keep retrying jobs that never got a runner ([#74](https://github.com/PyModel/agy-fast-rs/issues/74)) ([ed4f7aa](https://github.com/PyModel/agy-fast-rs/commit/ed4f7aadcf1e7efefd735112ddd3e62b55fb0b8b)) by @elkaix
* **search:** read optional paths and joined headers in Git config ([#73](https://github.com/PyModel/agy-fast-rs/issues/73)) ([bdfa112](https://github.com/PyModel/agy-fast-rs/commit/bdfa112eb80b40a038f4ddb830875d69193d326a)) by @elkaix

## [0.9.3](https://github.com/PyModel/agy-fast-rs/compare/v0.9.2...v0.9.3) (2026-12-23)


### Bug Fixes

* **ci:** repair the documentation check and slow macOS tests ([#70](https://github.com/PyModel/agy-fast-rs/issues/70)) ([3ce96d8](https://github.com/PyModel/agy-fast-rs/commit/3ce96d8ad2e2ca7c2af54e0112b5561de58754fe)) by @elkaix
* **plan-mode:** keep headless plan-mode runs alive ([#68](https://github.com/PyModel/agy-fast-rs/issues/68)) ([77b82b7](https://github.com/PyModel/agy-fast-rs/commit/77b82b7f1f3770fa8e87260f853af7e1d59a9433)) by @elkaix

## [0.9.2](https://github.com/PyModel/agy-fast-rs/compare/v0.9.1...v0.9.2) (2026-12-22)


### Bug Fixes

* **dashboard:** cut dashboard CPU and fix agy 1.6.2 routing ([#65](https://github.com/PyModel/agy-fast-rs/issues/65)) ([8454b20](https://github.com/PyModel/agy-fast-rs/commit/8454b20fa0139f1be85328a643d5aa10e4d4ac91)) by @elkaix


### Documentation

* **site:** add Simplified Chinese docs and a language button ([#67](https://github.com/PyModel/agy-fast-rs/issues/67)) ([2b834af](https://github.com/PyModel/agy-fast-rs/commit/2b834afe797f47600c0ab6356edd6dbf7ab7ba42)) by @elkaix, refs [#35](https://github.com/PyModel/agy-fast-rs/issues/35)

## [0.9.1](https://github.com/PyModel/agy-fast-rs/compare/v0.9.0...v0.9.1) (2026-12-22)


### Documentation

* **install:** install the upgraded Homebrew bundle everywhere ([95634c1](https://github.com/PyModel/agy-fast-rs/commit/95634c1bfb523d608bdff86f0dd7d47e2628cbbc)) by @elkaix
* **install:** install the upgraded Homebrew bundle everywhere ([8fc2dd1](https://github.com/PyModel/agy-fast-rs/commit/8fc2dd1ca76a2f8cf9f62aa44002e369b82b119b)) by @elkaix
* **install:** update from the Homebrew copy ([#62](https://github.com/PyModel/agy-fast-rs/issues/62)) ([779a89b](https://github.com/PyModel/agy-fast-rs/commit/779a89b44b12fb5e9f108615288007583bf80985)) by @elkaix
* **site:** bring the page up to v0.9.0 with a changelog ([ca4f88e](https://github.com/PyModel/agy-fast-rs/commit/ca4f88e6acc809931f2d6579a6786334464ab06b)) by @elkaix
* **site:** bring the page up to v0.9.0 with a changelog ([b2b66c6](https://github.com/PyModel/agy-fast-rs/commit/b2b66c6f2486854285e241b8552f68a21aefa3d5)) by @elkaix
* **site:** deploy only public versions and correct the review findings ([50f8b1c](https://github.com/PyModel/agy-fast-rs/commit/50f8b1c1f22d91d809431570d7d5a56f27242e62)) by @elkaix
* **site:** deploy the commit that was checked ([dfa4322](https://github.com/PyModel/agy-fast-rs/commit/dfa4322f62f865f1ff08c6d1621a1fa9c70258a7)) by @elkaix
* **site:** show errors of the deployment check and measure published rules ([859b2b7](https://github.com/PyModel/agy-fast-rs/commit/859b2b74fdfbc383e6bdbc76cb9c69bbab8a55ac)) by @elkaix
* **troubleshooting:** name the command that installs the new version ([eb2ef5f](https://github.com/PyModel/agy-fast-rs/commit/eb2ef5f7783c2438425f444bda1f7d68a6e8887b)) by @elkaix

## [0.9.0](https://github.com/PyModel/agy-fast-rs/compare/v0.8.2...v0.9.0) (2026-12-22)


### Highlights

* **Changed exit codes:** `doctor`, `install` and `update` exit with `1` when Antigravity cannot load the plugin. They called some of these installations healthy before.
* `doctor` checks the files that Antigravity loads and finds a disabled server or plugin. It prints the repair command, and warns when CLI sessions lose the MCP tools.
* `install` repairs interrupted, damaged and parallel installs. It keeps your `rules/*.local.md` and never replaces another plugin or a copy of the repository.
* `update` explains a used-up GitHub request limit and names two ways out.
* `apply_edits` names the file of a failed write.

### Bug Fixes

* close the review findings on the combined branch ([66f1963](https://github.com/PyModel/agy-fast-rs/commit/66f196346b4851626e5f933a438d64bb312b881d)) by @elkaix
* **doctor,routing:** detect CLI sessions that lose the MCP tools ([1969d0d](https://github.com/PyModel/agy-fast-rs/commit/1969d0d2160cfa7bec3e6fc34612b1543dfc1d1b)) by @elkaix
* **doctor:** detect and repair installs that Antigravity cannot load ([430472e](https://github.com/PyModel/agy-fast-rs/commit/430472e3ea59f7223a5d6d564f3a7fa159b2ceff)) by @elkaix
* **doctor:** detect CLI sessions that lose the MCP tools ([4cef6e9](https://github.com/PyModel/agy-fast-rs/commit/4cef6e938c8cfe21395984e289d251de0c6d258d)) by @elkaix
* **doctor:** fail when Antigravity cannot load the plugin ([6542a2e](https://github.com/PyModel/agy-fast-rs/commit/6542a2e90e7dd3aa72b36891c86e3a02541ee665)) by @elkaix
* **doctor:** keep the scope in repairs and recheck an update ([6d8431f](https://github.com/PyModel/agy-fast-rs/commit/6d8431fd4440f01ceeff3dff4feb70b3e308fd57)) by @elkaix
* **doctor:** print a foreign plugin path in one form ([44f48cf](https://github.com/PyModel/agy-fast-rs/commit/44f48cfd5a4b8020fdd53c0ebaefa65a59d87d11)) by @elkaix
* **doctor:** report a disabled server and hidden tools ([c0c33f7](https://github.com/PyModel/agy-fast-rs/commit/c0c33f752826afe819f778abb3c488f5215bfb92)) by @elkaix
* **doctor:** report skipped skill text and keep long CLI paths ([8465402](https://github.com/PyModel/agy-fast-rs/commit/846540294998822e04c1de7c0fb565a00c465177)) by @elkaix
* **edits:** name the file of a failed write ([fc98958](https://github.com/PyModel/agy-fast-rs/commit/fc98958d63841f35e15259a34f884ccc857b8e4a)) by @elkaix
* **install:** check large archives and uninstall what was selected ([3160b4f](https://github.com/PyModel/agy-fast-rs/commit/3160b4fc0622724bd16e86784117bbe849d20dc8)) by @elkaix
* **install:** close the findings of an independent review ([b0e0874](https://github.com/PyModel/agy-fast-rs/commit/b0e08744e0440146b9b21de2b586e67c11c84d47)) by @elkaix
* **install:** keep repository copies and lock out parallel installs ([001ca92](https://github.com/PyModel/agy-fast-rs/commit/001ca928bd0405495632b4611d184eb338e802cd)) by @elkaix
* **install:** leave no copy on Windows and wait for a live install ([bbee900](https://github.com/PyModel/agy-fast-rs/commit/bbee9001e9f4f8700fe53f2e2ea61eb19309d407)) by @elkaix
* **install:** lock files behind a link and keep large local rules ([4826234](https://github.com/PyModel/agy-fast-rs/commit/4826234eefa0a584a999a071a9a684e91621056c)) by @elkaix
* **install:** lock files behind a link and never drop a large local rule ([1a62b37](https://github.com/PyModel/agy-fast-rs/commit/1a62b375f1b957ecdd047de203a3be123729c69e)) by @elkaix
* **install:** protect other installs, backups and projects ([8235962](https://github.com/PyModel/agy-fast-rs/commit/823596272395af86ab499ab666f42996a99c27ae)) by @elkaix
* **install:** recover from damaged, interrupted and parallel installs ([1c6abb3](https://github.com/PyModel/agy-fast-rs/commit/1c6abb3976d810424064d5ae7160b48f1fc1914c)) by @elkaix
* **install:** repair a manifest without a name and explain a foreign one ([7ea8c87](https://github.com/PyModel/agy-fast-rs/commit/7ea8c8784724486eff93cd9af3067d4ba17fac8c)) by @elkaix
* **rules:** stop saying that agy -p has no MCP tools ([dde636f](https://github.com/PyModel/agy-fast-rs/commit/dde636fd7b0b3fe57375ff5b65ef464d77a55f98)) by @elkaix
* **update:** name the cause when a tag lookup fails ([449e7f3](https://github.com/PyModel/agy-fast-rs/commit/449e7f33a2fe3b62cee6749f39113ce2abd84764)) by @elkaix
* **update:** name the GitHub rate limit and the way out ([1cfb1fc](https://github.com/PyModel/agy-fast-rs/commit/1cfb1fca88c5c898e888cd7e5fa2f46797eaa59b)) by @elkaix


### Documentation

* **rules:** state the real cost of a tool call ([e835c3c](https://github.com/PyModel/agy-fast-rs/commit/e835c3c2963689a192985feea43406c46eeeecad)) by @elkaix

## [0.8.2](https://github.com/PyModel/agy-fast-rs/compare/v0.8.1...v0.8.2) (2026-12-21)


### Bug Fixes

* **dashboard:** close connections gracefully so responses are not reset ([d6ec275](https://github.com/PyModel/agy-fast-rs/commit/d6ec275bc0fd3b0c8bc1965e3cd7e211c79d873a)) by @elkaix
* **dashboard:** close connections gracefully so Windows clients get the full response ([8dbae82](https://github.com/PyModel/agy-fast-rs/commit/8dbae82aa74ccf102208a042e0413176ae512b31)) by @elkaix
* **dashboard:** never trust an mtime later than the read and test with a fixed clock ([e5324ca](https://github.com/PyModel/agy-fast-rs/commit/e5324ca99058a8cf0f1596eadb0b6e657a462e25)) by @elkaix
* **dashboard:** parse recently written transcripts again so a torn read cannot stick ([abd6d6a](https://github.com/PyModel/agy-fast-rs/commit/abd6d6aa47be21b49a21756d851ad60ac449fcc8)) by @elkaix
* **dashboard:** parse recently written transcripts again so a torn read cannot stick ([fa1e42e](https://github.com/PyModel/agy-fast-rs/commit/fa1e42e13a60cb5545f91557c743fc60377eb9c4)) by @elkaix
* **dashboard:** release a connection slot even when its thread never runs ([d937c3e](https://github.com/PyModel/agy-fast-rs/commit/d937c3efe29ed82403f7e06e3956c3103278b0d9)) by @elkaix
* **exec:** retry process starts that fail with ETXTBSY ([16e5160](https://github.com/PyModel/agy-fast-rs/commit/16e516066251ca996d8442d75d789ff31cdf609e)) by @elkaix
* **exec:** retry process starts that fail with ETXTBSY ([0991cad](https://github.com/PyModel/agy-fast-rs/commit/0991cadbf4e0f3547deea5e0ec2661f79b81b9a6)) by @elkaix
* **telemetry:** address CodeRabbit review and robustness findings ([07a3a15](https://github.com/PyModel/agy-fast-rs/commit/07a3a156b27355a2e8de63991b6b16af7cd5c022)) by @elkaix
* **telemetry:** harden CLI telemetry, flag aliases, and host routing ([9904930](https://github.com/PyModel/agy-fast-rs/commit/99049301d7f1cda3ebf4dd8b0bffcdd40230dadc)) by @elkaix
* **telemetry:** harden CLI telemetry, flag aliases, and host routing ([5a65928](https://github.com/PyModel/agy-fast-rs/commit/5a6592811615c3efca4b70915c64887084ce8939)) by @elkaix


### Documentation

* **tasks:** record the dashboard findings and their evidence ([f70c848](https://github.com/PyModel/agy-fast-rs/commit/f70c8482e9d7b8f111c0f86300d4e24cff8eb28d)) by @elkaix


### Code Refactoring

* **dashboard:** move the background watcher into its own module ([bc9b648](https://github.com/PyModel/agy-fast-rs/commit/bc9b648bef942dbb7a0cadee334a3f04b383457e)) by @elkaix

## [0.8.1](https://github.com/PyModel/agy-fast-rs/compare/v0.8.0...v0.8.1) (2026-12-21)


### Bug Fixes

* **telemetry:** account for every event a server fails to record ([92df54e](https://github.com/PyModel/agy-fast-rs/commit/92df54e443a6e77c3a3df1bca1ebb9e805fd6450)) by @elkaix
* **telemetry:** account for every event a server fails to record ([429032f](https://github.com/PyModel/agy-fast-rs/commit/429032f8e0102e2879c1ba5699b1f113fd422be1)) by @elkaix
* **telemetry:** address review of drop accounting ([4caf4e1](https://github.com/PyModel/agy-fast-rs/commit/4caf4e1ff8e51cc0ffd3506523e789425f523f3e)) by @elkaix
* **telemetry:** treat a short write as final ([95d46d5](https://github.com/PyModel/agy-fast-rs/commit/95d46d5f76edf6786f09b05cf40b74cc08226be6)) by @elkaix

## [0.8.0](https://github.com/PyModel/agy-fast-rs/compare/v0.7.2...v0.8.0) (2026-12-21)


### Features

* **brand:** apply AGY FAST brand kit and /token-dashboard skill ([f24a649](https://github.com/PyModel/agy-fast-rs/commit/f24a649d009ed2721eded23747f3d96fb4b2eadd)) by @elkaix
* **dashboard:** add usage replica, rounded shell, and custom dropdowns ([8da864b](https://github.com/PyModel/agy-fast-rs/commit/8da864b19e6550ed461bd4cc14c45cd85707b05f)) by @elkaix
* **dashboard:** embed zero-dependency live telemetry and token ledger ([acbdced](https://github.com/PyModel/agy-fast-rs/commit/acbdcedca8adf004f16a9aafc2c2b4d3ea2233f9)) by @elkaix
* **dashboard:** embed zero-dependency live telemetry and token ledger ([0fbed3a](https://github.com/PyModel/agy-fast-rs/commit/0fbed3a1667c454e4eec4228b2e9c9eb5b1208c9)) by @elkaix
* **dashboard:** refine UI to match gateway design and fix app.js ([182a97b](https://github.com/PyModel/agy-fast-rs/commit/182a97b3e6da08195fe6d68475f7e07ae9a572c3)) by @elkaix
* **hooks:** remind long sessions to batch shell searches ([e6bbf71](https://github.com/PyModel/agy-fast-rs/commit/e6bbf71754754e0424bf8234305182deeec4b44a)) by @elkaix
* **hooks:** remind long sessions to batch shell searches ([ef1a6aa](https://github.com/PyModel/agy-fast-rs/commit/ef1a6aafd45c230fb2a2621708faafe02b1c0d78)) by @elkaix


### Bug Fixes

* **dashboard,tests:** disable offline filters and isolate spill env ([9c0fb4b](https://github.com/PyModel/agy-fast-rs/commit/9c0fb4b7d3a37bb477d4d328788752a9c0b00617)) by @elkaix
* **dashboard:** address review findings and trim sort bloat ([e3c9928](https://github.com/PyModel/agy-fast-rs/commit/e3c9928a3c3b00c698a91ada06e301f262a3115c)) by @elkaix
* **dashboard:** poll watcher on elapsed time instead of ticks ([53abd7d](https://github.com/PyModel/agy-fast-rs/commit/53abd7d3291ac3929d075bef528bdb7762c6df8f)) by @elkaix
* **dashboard:** prevent stale window cache poisoning on refresh ([d9fd970](https://github.com/PyModel/agy-fast-rs/commit/d9fd970bf5cd0d7d217d7333bada26494e5d38e4)) by @elkaix
* **dashboard:** prevent stale window cache poisoning on refresh ([e1b65b0](https://github.com/PyModel/agy-fast-rs/commit/e1b65b083c58275b449af3bc28834fc554832702)) by @elkaix
* **dashboard:** resolve PR [#29](https://github.com/PyModel/agy-fast-rs/issues/29) review and architecture findings ([1eb073e](https://github.com/PyModel/agy-fast-rs/commit/1eb073ef3448412ac55ec4fb04767bc9804ad104)) by @elkaix
* **hooks:** address PR [#30](https://github.com/PyModel/agy-fast-rs/issues/30) review findings ([3d7ddd9](https://github.com/PyModel/agy-fast-rs/commit/3d7ddd91b4c3163772c94f6b3fddd68b160ff5a7)) by @elkaix

## [0.7.2](https://github.com/PyModel/agy-fast-rs/compare/v0.7.1...v0.7.2) (2026-12-20)


### Bug Fixes

* **benchmark:** compare cache misses per 100 turns ([240168e](https://github.com/PyModel/agy-fast-rs/commit/240168e7fa50d4f06d2692c31fdfb7bcb16469d0)) by @elkaix
* **config:** apply saved preferences in every Gemini home ([6aeefa0](https://github.com/PyModel/agy-fast-rs/commit/6aeefa07ec811d10a458ac924f1304a96a957abe)) by @elkaix
* **doctor,telemetry:** verify live versions and unify telemetry ([93233f5](https://github.com/PyModel/agy-fast-rs/commit/93233f5f7327a4272c8e7ff69e247d9dea9992e5)) by @elkaix
* **doctor:** probe the real ACP command and redact compact checks ([61eaa4d](https://github.com/PyModel/agy-fast-rs/commit/61eaa4dd14696f73705c0bd7743341446662480f)) by @elkaix
* **evals:** read the tool events of agy 1.6 ([f421be8](https://github.com/PyModel/agy-fast-rs/commit/f421be8599a84b16173086fe099d8112cab9d163)) by @elkaix
* **exec:** fall through like execvp when a found program cannot start ([35095ad](https://github.com/PyModel/agy-fast-rs/commit/35095adbf391a9c8595e3e199d5fa06365ac1d17)) by @elkaix
* **run-checks:** show the data a passing command prints ([bacd526](https://github.com/PyModel/agy-fast-rs/commit/bacd526563a79cdd9d63de0a6c8eccc7178113d9)) by @elkaix
* **search:** bound ignore-rule memory and cross-line regex time ([7326eee](https://github.com/PyModel/agy-fast-rs/commit/7326eeea41aa4e1b73384541bfed9fc5f0eff949)) by @elkaix
* **session-start:** fit the snapshot by whole items ([6bd4917](https://github.com/PyModel/agy-fast-rs/commit/6bd4917163b697d5eee0735da6535a5c85bcca64)) by @elkaix
* **snapshot:** fit the layout line in linear time ([32a220b](https://github.com/PyModel/agy-fast-rs/commit/32a220bf282e53f8b46e6518b50ff3138da7a4ec)) by @elkaix


### Performance Improvements

* **benchmark:** read only the transcripts inside the window ([60f5b2c](https://github.com/PyModel/agy-fast-rs/commit/60f5b2c3ec2f274f46e9682dcf65df6bbaea3295)) by @elkaix
* cut live latency and token friction, fix 27 defects ([e3f9948](https://github.com/PyModel/agy-fast-rs/commit/e3f99483bdc6770fbe7a575fd457e297f9527102)) by @elkaix
* **exec:** start git without forking the server ([de91b02](https://github.com/PyModel/agy-fast-rs/commit/de91b0226793fd3f6715e9dfd2f6aa4ec47ae555)) by @elkaix
* **rules:** route with 370 tokens instead of 1,007 ([a14fbfa](https://github.com/PyModel/agy-fast-rs/commit/a14fbfa4ef18d80596f6c3cac79c8a61ecba3b04)) by @elkaix
* **search:** keep warm caches valid by file identity ([7e2ab7d](https://github.com/PyModel/agy-fast-rs/commit/7e2ab7d6f53464b262f35d3b207abddabd93c9e0)) by @elkaix
* **search:** locate every match of a broad search ([9973211](https://github.com/PyModel/agy-fast-rs/commit/997321164a49f06277b6bc3265ed8fa93bff8a24)) by @elkaix


### Documentation

* describe broad answers, telemetry homes and swarm rules ([14fe160](https://github.com/PyModel/agy-fast-rs/commit/14fe1605649da5744b82fcb905741cb293168f93)) by @elkaix
* state the full token, memory and cold-search costs ([32ffc31](https://github.com/PyModel/agy-fast-rs/commit/32ffc31e7ad808aac57d9420b68d0f97e08fc05c)) by @elkaix
* **task:** record the final gates and live install ([b199042](https://github.com/PyModel/agy-fast-rs/commit/b1990424f2df1d89480f029553c57ad0d8021a17)) by @elkaix
* **task:** record the replays of the final build ([09ae3a6](https://github.com/PyModel/agy-fast-rs/commit/09ae3a668230175271e6b308f8cedea4633905ff)) by @elkaix

## [0.7.1](https://github.com/PyModel/agy-fast-rs/compare/v0.7.0...v0.7.1) (2026-12-20)


### Bug Fixes

* **installer,updater:** resolve PR [#24](https://github.com/PyModel/agy-fast-rs/issues/24) CodeRabbit findings ([b4abaf2](https://github.com/PyModel/agy-fast-rs/commit/b4abaf230874ab0a3b90b477fffe11cc9d38a289)) by @elkaix
* **installer:** address CodeRabbit review findings on PR [#24](https://github.com/PyModel/agy-fast-rs/issues/24) ([6c583c9](https://github.com/PyModel/agy-fast-rs/commit/6c583c9a38328f3940465fd00b39e938c3cbe923)) by @elkaix
* **installer:** normalize bare agy-fast-mcp command on Windows ([0deecb2](https://github.com/PyModel/agy-fast-rs/commit/0deecb255537f6f0db1cd825fd5424fb4e5e10e9)) by @elkaix
* **telemetry,windows:** harden tracing, spills, and Windows CI gates ([e4c5114](https://github.com/PyModel/agy-fast-rs/commit/e4c5114364112cc4bc18462c9f453a0766dc9dfa)) by @elkaix
* **telemetry/windows:** harden tracing, spills, and Windows CI gates ([577f88e](https://github.com/PyModel/agy-fast-rs/commit/577f88ec20d087e65a2b9650f0458b418bbd3d7e)) by @elkaix
* tighten external shim roots, dst symlinks, and raw ctrl chars ([719c931](https://github.com/PyModel/agy-fast-rs/commit/719c931de5735e65d00cc4e3cabd44868666b1ce)) by @elkaix
* unlock unix updater flock on drop and tighten shim checks ([482a818](https://github.com/PyModel/agy-fast-rs/commit/482a818142a1e7143e91813685bc504b745b3dad)) by @elkaix
* verify content hash on racy outline and skeleton cache hits ([9485588](https://github.com/PyModel/agy-fast-rs/commit/9485588fbb1e11f4c9d163d6ac131cecd9866dd2)) by @elkaix
* **windows:** remove needless return in win_sys32_bin ([a8cd972](https://github.com/PyModel/agy-fast-rs/commit/a8cd9720cb75122612a08e264f1aa943faa60518)) by @elkaix


### Code Refactoring

* **installer:** use native agy lifecycle and halve install stack ([33b6df0](https://github.com/PyModel/agy-fast-rs/commit/33b6df040cc827d3794899e57890d00a4932fa68)) by @elkaix

## [0.7.0](https://github.com/PyModel/agy-fast-rs/compare/v0.6.0...v0.7.0) (2026-12-20)


### Features

* accelerate outlines/related, add local telemetry, and harden modules ([baabaf8](https://github.com/PyModel/agy-fast-rs/commit/baabaf8ff0ad04e510a589aa8a2fafe5148ff6b1)) by @elkaix
* **telemetry:** add local flight recorder, CLI, and advisor ([6d717d3](https://github.com/PyModel/agy-fast-rs/commit/6d717d3220d716633e5c74096ad2c4a7f286b481)) by @elkaix


### Bug Fixes

* **security:** fail closed on checksums, atomic sync, safe dir heal ([4a90822](https://github.com/PyModel/agy-fast-rs/commit/4a90822b8e3bd6a4b82dd65617269c443ae43b4d)) by @elkaix
* **windows:** repair cfg(windows) and cfg(not(unix)) imports ([2f9e5be](https://github.com/PyModel/agy-fast-rs/commit/2f9e5bef109e91fda76871da4cb7aea313c09523)) by @elkaix


### Performance Improvements

* prune search paths early and skip cached outline workers ([b9b02a3](https://github.com/PyModel/agy-fast-rs/commit/b9b02a33ab1679fda36c88c7fc16a7d37eb81f03)) by @elkaix
* **scripts:** preserve local MSRV 1.88 target cache in check.sh ([1bd792c](https://github.com/PyModel/agy-fast-rs/commit/1bd792ccea202b607e05d74ed9f0af187e403fee)) by @elkaix
* speed up indexed searches and cached outlines ([ebf3ea0](https://github.com/PyModel/agy-fast-rs/commit/ebf3ea0bff0545aa94d12214d8d9657d41a0684a)) by @elkaix
* **telemetry:** memoize workspace hash and trim hot-path allocs ([46d49f5](https://github.com/PyModel/agy-fast-rs/commit/46d49f5c6c50327fe195ce0c91ede12219919a9b)) by @elkaix
* **zap:** accelerate outlines/related scans and add property tests ([d681ae3](https://github.com/PyModel/agy-fast-rs/commit/d681ae3557e2386ae5769a3d2330792867f27dce)) by @elkaix


### Documentation

* **benchmarks:** add Rust vs TypeScript charts to README and Pages ([c999986](https://github.com/PyModel/agy-fast-rs/commit/c9999864f3069a6abc05393cbce1afc843aff719)) by @elkaix


### Code Refactoring

* **benchmark:** split and deduplicate modules under 1000 lines ([46b25e4](https://github.com/PyModel/agy-fast-rs/commit/46b25e4d7f52de2c804ed52bca53f57c6d7bab1e)) by @elkaix
* close S1/S2/doctor telemetry and split Wave 1 modules ([55db755](https://github.com/PyModel/agy-fast-rs/commit/55db755669c47b889e2812ba1f82e2bece4f8d6a)) by @elkaix
* **outliners:** share lex helpers and split 8 outliners ([6e468ed](https://github.com/PyModel/agy-fast-rs/commit/6e468ed030f8a46217c0304c0f9e2f2c30c6b970)) by @elkaix
* **windows:** split exec_utils/windows into 5 submodules ([fc3129e](https://github.com/PyModel/agy-fast-rs/commit/fc3129ea1bf96b67e825df0c23056c05f09b1e0f)) by @elkaix

## [0.6.0](https://github.com/PyModel/agy-fast-rs/compare/v0.5.0...v0.6.0) (2026-12-19)


### Features

* guard edits and validate cached search results ([abbca52](https://github.com/PyModel/agy-fast-rs/commit/abbca52b8815cb8fdaee23d86e1de67cf750f8ca)) by @elkaix
* speed up repeated searches and guard multi-file edits ([efb3ef0](https://github.com/PyModel/agy-fast-rs/commit/efb3ef0851cb6006218b2216c9630fb0e651fce4)) by @elkaix


### Bug Fixes

* **edits:** close Windows write handles before verification ([87e4abc](https://github.com/PyModel/agy-fast-rs/commit/87e4abc607494e5a2a0b571325f82286fe557d88)) by @elkaix
* **edits:** pass the optional directory identity by value ([3aadd66](https://github.com/PyModel/agy-fast-rs/commit/3aadd664ea8f73a204b336d2ad73279cce739335)) by @elkaix
* **evals:** measure the reported sample count for each latency ([3116edf](https://github.com/PyModel/agy-fast-rs/commit/3116edff624a2eaeb81c44b16261f6e78712848d)) by @elkaix
* protect verification rollback and recheck indexed search results ([1d43e1f](https://github.com/PyModel/agy-fast-rs/commit/1d43e1f7417b207386dff3084c71f9c1270dc814)) by @elkaix
* **snapshot:** handle unlimited byte budgets without overflow ([71b6d1e](https://github.com/PyModel/agy-fast-rs/commit/71b6d1efdea83e8e0ece57704a927a11efdcf966)) by @elkaix


### Performance Improvements

* **output:** compact logs and bound serialized MCP responses ([e9eba39](https://github.com/PyModel/agy-fast-rs/commit/e9eba3916fcde488b45c4d99da21e13a96260440)) by @elkaix
* **search:** index trigrams and share concurrent directory walks ([6a5fae6](https://github.com/PyModel/agy-fast-rs/commit/6a5fae664c4d51417a47014e01f86f04208b0897)) by @elkaix
* **snapshot:** put stable context first and honor ignore rules ([595ac36](https://github.com/PyModel/agy-fast-rs/commit/595ac360b8be2575799c4b4c3326a1a567ab2c30)) by @elkaix


### Documentation

* record release benchmarks and adoption checks ([71350a1](https://github.com/PyModel/agy-fast-rs/commit/71350a170414e200165b3425976e8479d52fc3e9)) by @elkaix

## [0.5.0](https://github.com/PyModel/agy-fast-rs/compare/v0.4.0...v0.5.0) (2026-12-19)


### Features

* Zap polyglot robustness, speed and safety pass ([c08e39d](https://github.com/PyModel/agy-fast-rs/commit/c08e39df098cd68955ad76d968563282afa734ac)) by @elkaix


### Bug Fixes

* address PR [#18](https://github.com/PyModel/agy-fast-rs/issues/18) review findings and Windows CI warnings ([3b43787](https://github.com/PyModel/agy-fast-rs/commit/3b43787f0d891e4f188eb3c3cd7fc75e9dfabab8)) by @ghosti95
* **installer,outliners,tools:** close PR [#18](https://github.com/PyModel/agy-fast-rs/issues/18) P1/P2 review findings ([2fa242b](https://github.com/PyModel/agy-fast-rs/commit/2fa242be6289a578eaca94b3a564dc344dbbca0c)) by @elkaix
* **outliners:** harden polyglot extraction across Rust, Go, TS, Python and C-like languages ([4b78430](https://github.com/PyModel/agy-fast-rs/commit/4b784303b25213386f486b0318b498eb85e101a2)) by @elkaix
* **phase2:** secure doctor probes, updater, installer and benchmark paths ([634434a](https://github.com/PyModel/agy-fast-rs/commit/634434a86dba7300deab64ea9aa0f2e8ca7cfac0)) by @elkaix
* resolve follow-up PR [#18](https://github.com/PyModel/agy-fast-rs/issues/18) review findings ([e52d07e](https://github.com/PyModel/agy-fast-rs/commit/e52d07eaf2a72021823a0a7721923946e7db119e)) by @ghosti95
* satisfy Windows clippy in staging probe ([4821025](https://github.com/PyModel/agy-fast-rs/commit/4821025eaca494c1cc55a7bf8a959e89c031e01c)) by @ghosti95
* **search,cache,doctor:** close 5 edge-case review findings on PR [#18](https://github.com/PyModel/agy-fast-rs/issues/18) ([a188864](https://github.com/PyModel/agy-fast-rs/commit/a188864ab84a154230a00e0cc7eded4bcda7c68b)) by @elkaix
* **search:** compare canonical related target against ws.canon_cwd ([1bd9271](https://github.com/PyModel/agy-fast-rs/commit/1bd927197c9c64a0dc04573b844cdec0adaaa3eb)) by @elkaix
* **tools:** make search, slices and edits deadline-, cap- and rollback-safe ([8a8c155](https://github.com/PyModel/agy-fast-rs/commit/8a8c155dff60145a25002e6bc1a002b980f57fee)) by @elkaix
* **utils:** harden snapshot, ignore, cache, spill and output filtering ([4e09045](https://github.com/PyModel/agy-fast-rs/commit/4e090458fc1baacc583f1d14e16a86d954021d07)) by @elkaix


### Performance Improvements

* **runtime:** cut CLI/MCP cold start, framing and process-spawn overhead ([76599fd](https://github.com/PyModel/agy-fast-rs/commit/76599fdf3a38b062192d3bd4ce6e06f30bbbf146)) by @elkaix
* **search,cli:** fuse multi-query batch_search walks/reads and add zero-Tokio sync CLI ([a021869](https://github.com/PyModel/agy-fast-rs/commit/a02186991bc1cfd541fcfd1d930e378d1ad61b2b)) by @elkaix


### Documentation

* **readme:** add latest release downloads and Homebrew tap badges ([2e41b15](https://github.com/PyModel/agy-fast-rs/commit/2e41b158976b4e9961a0ac0642b486f09d9bb7e1)) by @elkaix
* **readme:** keep only CI, release downloads, and Antigravity badges ([0602f5a](https://github.com/PyModel/agy-fast-rs/commit/0602f5af0e143d47e75a7efcd889df3eb4b93aaa)) by @elkaix

## [0.4.0](https://github.com/PyModel/agy-fast-rs/compare/v0.3.0...v0.4.0) (2026-12-19)


### Features

* adopt parallel search, MCP annotations/progress, Ruby/PHP outliners, native stress/suggest benchmarks, and container/Termux support ([596515e](https://github.com/PyModel/agy-fast-rs/commit/596515e0ff93e10ca02988e89ccd7954e61f4cd0)) by @elkaix
* parallel search, MCP annotations/progress, native stress/suggest benchmarks, and ARM64/Termux ([360339d](https://github.com/PyModel/agy-fast-rs/commit/360339d65dad8d754d726c670273bc98ddd71141)) by @elkaix


### Bug Fixes

* address PR review findings across batch_search, stress/suggest benchmarks, native updater, and docs; focus outliners on Go/Rust/TS ([3cd2eed](https://github.com/PyModel/agy-fast-rs/commit/3cd2eedcbcc127a992088c599e50bbe8d8dd8b64)) by @elkaix
* bound batch_search join wait by deadline, quote Windows PowerShell --target, handle zero-session suggest output, and qualify Termux rule preservation ([70f577b](https://github.com/PyModel/agy-fast-rs/commit/70f577b62185b8e8051767e1956945ef086daf3c)) by @elkaix

## [0.3.0](https://github.com/PyModel/agy-fast-rs/compare/v0.2.0...v0.3.0) (2026-12-18)


### Features

* **phase2:** add native self-update, Windows ps1 shims, and doctor hygiene ([3c0a176](https://github.com/PyModel/agy-fast-rs/commit/3c0a176f699f7750a54f55537dd5f3f22dd8a8ad)) by @elkaix
* **phase2:** add native self-update, Windows ps1 shims, and doctor storage/hygiene checks ([21e4c75](https://github.com/PyModel/agy-fast-rs/commit/21e4c75a1a528a75f662d66628cf42f789ffc290)) by @elkaix


### Bug Fixes

* address CodeRabbit review findings across updater, shims, hygiene, and installers ([71442f8](https://github.com/PyModel/agy-fast-rs/commit/71442f89f43550af0f92f94130c61f90a695f63b)) by @elkaix
* **install:** harden release downloads, Rosetta detection, and embedded bundle source ([23717cd](https://github.com/PyModel/agy-fast-rs/commit/23717cdbc9c7ecd2a98a86301f02ff1d3d22c043)) by @elkaix
* **updater:** accelerate Windows zip extraction with System32 tar and silent PowerShell progress ([e5992db](https://github.com/PyModel/agy-fast-rs/commit/e5992dbfaed94a04bfda145911bf6d53e102428a)) by @elkaix

## [0.2.0](https://github.com/PyModel/agy-fast-rs/compare/v0.1.0...v0.2.0) (2026-12-18)


### Features

* Antigravity/agy auto-install integration, documentation, and eval suite ([c51b895](https://github.com/PyModel/agy-fast-rs/commit/c51b8953142308437ef6bac9bd657efd52ffe51c)) by @elkaix
* **docs:** add GitHub Pages docs site with measured release benchmarks and charts ([0dbb86a](https://github.com/PyModel/agy-fast-rs/commit/0dbb86abcebd8a6595fdb9a934966dd56240b90b)) by @elkaix
* **docs:** add GitHub Pages docs site with measured release benchmarks and charts ([2c719c8](https://github.com/PyModel/agy-fast-rs/commit/2c719c85d370af6d3efaf06a28b665bade7364fa)) by @elkaix
* **docs:** add GitHub SVG icon, static corner copy icons, and README docs link ([c8f3911](https://github.com/PyModel/agy-fast-rs/commit/c8f3911e73c6d119978ed8cc1a1d857ac17d3056)) by @elkaix
* initial pure-Rust agy-fast-rs MCP server and CLI ([dd2e26b](https://github.com/PyModel/agy-fast-rs/commit/dd2e26bbb506077d8e60c61ef239a54f561fd068)) by @elkaix
* **installer:** add Antigravity/agy auto-install, embedded bundle, PATH shims, and doctor probes ([e8615f8](https://github.com/PyModel/agy-fast-rs/commit/e8615f87e75976328d171091ff3d010f2b7adb4f)) by @elkaix
* **release:** add pymodel-release-bot contributor credits, post-release automation, CI hardening, and docs theme icon ([0770211](https://github.com/PyModel/agy-fast-rs/commit/0770211c30a7ab7821779239b886b56b3a12eec3)) by @elkaix
* **release:** add pymodel-release-bot credits, post-release CI, and docs theme icon ([240bf02](https://github.com/PyModel/agy-fast-rs/commit/240bf029bb5668412c2a543d2b16c5c41e474b5c)) by @elkaix


### Bug Fixes

* **ci:** resolve Windows Clippy/cmd hook issues and macOS Bash 3.2 array expansion ([63c032c](https://github.com/PyModel/agy-fast-rs/commit/63c032c58ba3fbae0a8f327697fafc021d03dd48)) by @elkaix
* **installer:** harden shim ownership, native config staging, doctor probes, and installers ([a91e92d](https://github.com/PyModel/agy-fast-rs/commit/a91e92dea5f93c15ace970805dd6f58097a4f67b)) by @elkaix
* **installer:** normalize POSIX separators in hook renderer for Windows tests ([e94b4a9](https://github.com/PyModel/agy-fast-rs/commit/e94b4a9d9177aea2fc47a6fe5b680b5b712a35a0)) by @elkaix
* **installer:** scope unix-only imports to cfg(unix) for Windows CI ([c4b9d38](https://github.com/PyModel/agy-fast-rs/commit/c4b9d382fd2a1fb8d18fa4c85b06fd2f9f858646)) by @elkaix
* resolve Windows Clippy lints and inherited CI env in tests ([de9d237](https://github.com/PyModel/agy-fast-rs/commit/de9d2379593dbb74a64682c42b28515fd0df4cc1)) by @elkaix


### Documentation

* add Antigravity integration, architecture, evals, troubleshooting, and research guides ([3a789d6](https://github.com/PyModel/agy-fast-rs/commit/3a789d652e882529479d081411886abe1c909621)) by @elkaix
* **readme:** add dark/light SVG banner and status/stack badges ([78dda4c](https://github.com/PyModel/agy-fast-rs/commit/78dda4ce42706d652c51f90026361c6c008b66ca)) by @elkaix
* **readme:** replace title with dark/light SVG banner and status/stack badges ([487fe80](https://github.com/PyModel/agy-fast-rs/commit/487fe804f1b87a7cb99d82a1983ea7b947e7a96d)) by @elkaix


### Code Refactoring

* adopt bounded runtime shutdown and remove redundant clones ([f0aac9d](https://github.com/PyModel/agy-fast-rs/commit/f0aac9db588761746f9bc1861b0b5185fb146751)) by @elkaix

## [0.1.0] - 2026-12-18

### Added
- Standalone pure-Rust MCP stdio server and CLI accelerator (`agy-fast-mcp`) with zero Node.js or OpenSSL runtime dependencies.
- Five batched MCP tools: `batch_search`, `apply_edits`, `quick_outline`, `read_slices`, and `run_checks`.
- Built-in `--cli` runner, `session-start` workspace snapshot hook, `benchmark` transcript analyzer, `updater`, and `installer` (`install`, `config`, `status`, `doctor`, `swarm-brief`).
- Defensive-design hardening across path normalization, `O_NOFOLLOW` bounded file reads, symlink/TOCTOU confinement, strict HTTPS redirect validation, MCP framing/concurrency bounds, RAII process-group cleanup, atomic read-only rollback, and OS-CSPRNG temp/spill naming.
- Property-based (`proptest`) and adversarial regression test suite (`tests/defensive_regressions.rs`).
- Pure-Rust plugin manifests (`plugin.json`, `mcp_config.json`, `hooks.json`, `rules/AGENTS.md`) and atomic `scripts/cutover.sh` with `--rollback`.
