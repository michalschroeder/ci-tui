# Changelog

## [1.2.2](https://github.com/michalschroeder/ci-tui/compare/v1.2.1...v1.2.2) (2027-01-01)


### Bug Fixes

* **deps:** pin dependencies ([#394](https://github.com/michalschroeder/ci-tui/issues/394)) ([5d6fe8d](https://github.com/michalschroeder/ci-tui/commit/5d6fe8dafa02e9b9eb1e7bd54230c53f95af3c4e))
* **deps:** update rust crate ansi-to-tui to v9 ([#384](https://github.com/michalschroeder/ci-tui/issues/384)) ([9ac9832](https://github.com/michalschroeder/ci-tui/commit/9ac9832e85e4631f2c3abc75bc09ba7766bb37a2))
* **deps:** update rust crates (non-major) ([#391](https://github.com/michalschroeder/ci-tui/issues/391)) ([eae6df8](https://github.com/michalschroeder/ci-tui/commit/eae6df891d21adad86f28474a56978cfe4a2d2d9))
* **deps:** update rust crates (non-major) ([#399](https://github.com/michalschroeder/ci-tui/issues/399)) ([b897844](https://github.com/michalschroeder/ci-tui/commit/b8978448d9acd696edcdabd15e8c84411b074591))
* don't wait for backgrounded processes holding output pipes after a command exits ([#393](https://github.com/michalschroeder/ci-tui/issues/393)) ([d960192](https://github.com/michalschroeder/ci-tui/commit/d960192d2e1c44e3e5a114474a2ad1a0da76deca))
* make JUnit testsuite time the group's wall time ([#387](https://github.com/michalschroeder/ci-tui/issues/387)) ([f36e599](https://github.com/michalschroeder/ci-tui/commit/f36e5992b963840a7b81371878c8d780fa40b24b))
* reject --watch when stdout is not a terminal ([#386](https://github.com/michalschroeder/ci-tui/issues/386)) ([56a230c](https://github.com/michalschroeder/ci-tui/commit/56a230cbabec07420ccedbd314e203b8ffc2a50a))
* stop typing Ctrl / Alt keys into the search query ([#392](https://github.com/michalschroeder/ci-tui/issues/392)) ([c764e17](https://github.com/michalschroeder/ci-tui/commit/c764e1729931e7843b005bae073b6905f96e508b))
* truncate --output in place at start instead of unlinking it ([#388](https://github.com/michalschroeder/ci-tui/issues/388)) ([c779ac5](https://github.com/michalschroeder/ci-tui/commit/c779ac5153f0fc2328c2d6ebf4a801aaa1dfcf60))

## [1.2.1](https://github.com/michalschroeder/ci-tui/compare/v1.2.0...v1.2.1) (2026-12-06)


### Bug Fixes

* apply env (own and global) to host pre-commands ([#378](https://github.com/michalschroeder/ci-tui/issues/378)) ([3a57266](https://github.com/michalschroeder/ci-tui/commit/3a5726638b51f3b9fc7ee9d5544fc6449a513940))
* exit 130 when the TUI quits before the run settled ([#382](https://github.com/michalschroeder/ci-tui/issues/382)) ([688dacc](https://github.com/michalschroeder/ci-tui/commit/688dacc50264769f2d418168c83e0fa4b59319aa))
* exit cleanly on closed stdout or full disk in console modes ([#377](https://github.com/michalschroeder/ci-tui/issues/377)) ([fc19d68](https://github.com/michalschroeder/ci-tui/commit/fc19d68bf26c598bc94659a2ed636b9564513db6))
* hash the config text as written for the result cache ([#372](https://github.com/michalschroeder/ci-tui/issues/372)) ([bcc9b03](https://github.com/michalschroeder/ci-tui/commit/bcc9b0382dff6bf1a34dd3c7f14359cc30a3df12))
* keep partial output of timed-out pre-commands and unterminated last lines ([#381](https://github.com/michalschroeder/ci-tui/issues/381)) ([71002a6](https://github.com/michalschroeder/ci-tui/commit/71002a698564a92a40d000559e98b162f6b168f1))
* pass env keys that are not shell identifiers to commands ([#373](https://github.com/michalschroeder/ci-tui/issues/373)) ([e75ec54](https://github.com/michalschroeder/ci-tui/commit/e75ec5444bb72d4faf98a4cf88aa40edf06eb639))
* reject non-string YAML scalars in string config fields ([#375](https://github.com/michalschroeder/ci-tui/issues/375)) ([1e10986](https://github.com/michalschroeder/ci-tui/commit/1e10986889af77aff49825155c3dd363bbf58c5a))
* say why --fix ran no fix command instead of blaming the config ([#376](https://github.com/michalschroeder/ci-tui/issues/376)) ([1cc8e0f](https://github.com/michalschroeder/ci-tui/commit/1cc8e0f39cdc19fbcb1a465d9198846bc3f8e4cf))
* shell-quote volume_mount, work_dir and image in plain-image docker run ([#380](https://github.com/michalschroeder/ci-tui/issues/380)) ([f868d17](https://github.com/michalschroeder/ci-tui/commit/f868d17b64f4567f8e30e6370e17fed130ca6e8a))
* show both streams of a failed fix and run --fix with the check's env and timeout ([#379](https://github.com/michalschroeder/ci-tui/issues/379)) ([7ba985d](https://github.com/michalschroeder/ci-tui/commit/7ba985dd77461fdf1a71b8affdd1b5a94258692e))

## [1.2.0](https://github.com/michalschroeder/ci-tui/compare/v1.1.0...v1.2.0) (2026-11-29)


### Features

* **simple:** honest summary when nothing ran ([#356](https://github.com/michalschroeder/ci-tui/issues/356)) ([a3fd715](https://github.com/michalschroeder/ci-tui/commit/a3fd7154059f1d12d9fff067854788e6b8d37ecd))
* **ui:** CPU/MEM as one header line, graph panel opt-in ([#362](https://github.com/michalschroeder/ci-tui/issues/362)) ([fae28e7](https://github.com/michalschroeder/ci-tui/commit/fae28e7fc7838ced8a2c8b843dc94e7df12d0e78))
* **ui:** distinct glyphs for allowed failures and not-run checks ([#361](https://github.com/michalschroeder/ci-tui/issues/361)) ([07a0888](https://github.com/michalschroeder/ci-tui/commit/07a088807c591810c6c67f185604f2545696fe2f))
* **ui:** footer wraps onto two rows; version moves to help overlay ([#355](https://github.com/michalschroeder/ci-tui/issues/355)) ([4d1d8ed](https://github.com/michalschroeder/ci-tui/commit/4d1d8ed152d6ce08ab186689ac2d5877c77574e3))
* **ui:** one-row header ([#359](https://github.com/michalschroeder/ci-tui/issues/359)) ([60a2773](https://github.com/michalschroeder/ci-tui/commit/60a2773b4c65aa0984a94dc8537eedfedbd8c3a9))
* **ui:** zoom the output panel to full screen ([#358](https://github.com/michalschroeder/ci-tui/issues/358)) ([e9768a9](https://github.com/michalschroeder/ci-tui/commit/e9768a90d47925096e042f6a25162058d5e60c55))


### Bug Fixes

* deleted files trigger matching checks and invalidate cached passes ([#370](https://github.com/michalschroeder/ci-tui/issues/370)) ([4bfc5a1](https://github.com/michalschroeder/ci-tui/commit/4bfc5a172426c36c494f1ad9bc231f979cbd8fee))
* **deps:** update rust crate notify to v9 ([#366](https://github.com/michalschroeder/ci-tui/issues/366)) ([3c14ba7](https://github.com/michalschroeder/ci-tui/commit/3c14ba75696bf433195d1ca1b36b91420909722f))
* drop submodule and nested-repo directories from changed files ([#368](https://github.com/michalschroeder/ci-tui/issues/368)) ([5cfc8f7](https://github.com/michalschroeder/ci-tui/commit/5cfc8f7770db85c3d8b02e6621ad6322e0794589))
* **init:** detect base_branch from the repo and name it in the exit-3 hint ([#360](https://github.com/michalschroeder/ci-tui/issues/360)) ([41a0288](https://github.com/michalschroeder/ci-tui/commit/41a0288a4ccc34940ab093449880c0712b9769ee))
* match grep_search patterns as Rust regex with literal placeholder values ([#371](https://github.com/michalschroeder/ci-tui/issues/371)) ([a8e3941](https://github.com/michalschroeder/ci-tui/commit/a8e3941c956d040c97066a997fb88150b6318034))
* normalize --files paths and warn on paths outside the project ([#369](https://github.com/michalschroeder/ci-tui/issues/369)) ([3fb1e9a](https://github.com/michalschroeder/ci-tui/commit/3fb1e9a399219e3fb3ade5b41ac8f30896217c56))
* reject duplicate keys in ci-tui.yaml regardless of local overrides ([#367](https://github.com/michalschroeder/ci-tui/issues/367)) ([3c631b3](https://github.com/michalschroeder/ci-tui/commit/3c631b36fcc66af641d094ba798bc7cb9b7d0b54))
* report Docker setup errors as exit 3 with the cause ([#363](https://github.com/michalschroeder/ci-tui/issues/363)) ([25a344a](https://github.com/michalschroeder/ci-tui/commit/25a344afade207cf3e79ef13e5bed36c3b8446e9))

## [1.1.0](https://github.com/michalschroeder/ci-tui/compare/v1.0.0...v1.1.0) (2026-11-20)


### Features

* make on_demand checks manual-only whatever their triggers match ([#268](https://github.com/michalschroeder/ci-tui/issues/268)) ([84f14c0](https://github.com/michalschroeder/ci-tui/commit/84f14c06a9e83cc1a543ea114e94f91614aa3a24))


### Bug Fixes

* drop untracked nested git repos from changed files ([#342](https://github.com/michalschroeder/ci-tui/issues/342)) ([7418478](https://github.com/michalschroeder/ci-tui/commit/741847839a190f6bded86f8b83c32b42244b1d32))
* list changed files relative to the exec root so docker subdirectory configs resolve ([#343](https://github.com/michalschroeder/ci-tui/issues/343)) ([c14974b](https://github.com/michalschroeder/ci-tui/commit/c14974b98d163c96fcf0aa66e846a48be89bb52b))
* list untracked files repo-relative when the config sits in a subdirectory ([#280](https://github.com/michalschroeder/ci-tui/issues/280)) ([06e2538](https://github.com/michalschroeder/ci-tui/commit/06e25385adfa1d048d551bf4220a8a864179ff2a))
* show release version and short hash in the TUI footer ([#344](https://github.com/michalschroeder/ci-tui/issues/344)) ([04a2c89](https://github.com/michalschroeder/ci-tui/commit/04a2c898b9693b491b6eb1fe5f613958c32a0ba3))


### Documentation

* dogfood with the published ci-tui image instead of a host binary ([300fd03](https://github.com/michalschroeder/ci-tui/commit/300fd0307c85927956e7f3ae26ba10cdcb3792c1))
* gate commits with ci-tui instead of make ci ([39d6ea8](https://github.com/michalschroeder/ci-tui/commit/39d6ea8123b6b0149d5acb230509771332f21102))

## [1.0.0](https://github.com/michalschroeder/ci-tui/compare/v0.6.0...v1.0.0) (2026-11-05)


### ⚠ BREAKING CHANGES

* typed docker mode (compose vs plain image) ([#239](https://github.com/michalschroeder/ci-tui/issues/239))
* resolve service containers via docker compose ([#233](https://github.com/michalschroeder/ci-tui/issues/233))

### Features

* add --color auto|always|never, no color when stdout is not a terminal ([#223](https://github.com/michalschroeder/ci-tui/issues/223)) ([22efe34](https://github.com/michalschroeder/ci-tui/commit/22efe349c6d5d783f53274cdb1a556e6fc2118db))
* config discovery (walk up to repo root) and ci-tui.local.yaml overrides ([#240](https://github.com/michalschroeder/ci-tui/issues/240)) ([43c8538](https://github.com/michalschroeder/ci-tui/commit/43c853870c7ba8b6087f98e34395761e5fd9cc54))
* configurable pre_command failure behavior (on_failure) ([#246](https://github.com/michalschroeder/ci-tui/issues/246)) ([a0855fa](https://github.com/michalschroeder/ci-tui/commit/a0855fa38ffa88260812a8267e85a9266e518f4d))
* per-check allow_failure ([#243](https://github.com/michalschroeder/ci-tui/issues/243)) ([67bd898](https://github.com/michalschroeder/ci-tui/commit/67bd8985b22a1aaa2ac7657cc92c0b3f78a79b9c))
* run image as project owner, add docker.user ([#236](https://github.com/michalschroeder/ci-tui/issues/236)) ([#238](https://github.com/michalschroeder/ci-tui/issues/238)) ([379e8b0](https://github.com/michalschroeder/ci-tui/commit/379e8b042f303666b7841f1dab051a28bbdfbdfc))


### Bug Fixes

* apply group stop_on_failure ([#250](https://github.com/michalschroeder/ci-tui/issues/250)) ([cabad85](https://github.com/michalschroeder/ci-tui/commit/cabad85e1be4b8fbe86e6918d75a55bf6925be31))
* **deps:** update rust crate sysinfo to 0.40 ([#260](https://github.com/michalschroeder/ci-tui/issues/260)) ([6c88dfa](https://github.com/michalschroeder/ci-tui/commit/6c88dfaf55de7531bc0ead8318b29cb06b851b0e))
* detect file &lt;-&gt; symlink type changes in git diff ([#255](https://github.com/michalschroeder/ci-tui/issues/255)) ([4b5b260](https://github.com/michalschroeder/ci-tui/commit/4b5b260bd2a7e98e14682f0fda6bff65193ef129))
* don't follow symlinks when saving logs ([#252](https://github.com/michalschroeder/ci-tui/issues/252)) ([60da83e](https://github.com/michalschroeder/ci-tui/commit/60da83eace6ff32247cf8969fc366635cf368167))
* honor cancel issued before a spawned run registers ([#264](https://github.com/michalschroeder/ci-tui/issues/264)) ([cb1fefe](https://github.com/michalschroeder/ci-tui/commit/cb1fefe5f952ce31252ff20f1846417cfbc806c3))
* normalize --files from config dir, drop redundant notify OR ([#241](https://github.com/michalschroeder/ci-tui/issues/241)) ([2ba675e](https://github.com/michalschroeder/ci-tui/commit/2ba675e39ec337a5f2cde48b77c12abe1aceee6d))
* re-run --watch saves the owed run did not cover ([#263](https://github.com/michalschroeder/ci-tui/issues/263)) ([934b7cb](https://github.com/michalschroeder/ci-tui/commit/934b7cbdd0e1d9b87c7ece964b8a8d7782cf85a5))
* read git paths NUL-separated so quoted names don't skip checks ([#253](https://github.com/michalschroeder/ci-tui/issues/253)) ([8d9bb15](https://github.com/michalschroeder/ci-tui/commit/8d9bb151bdf7b6114e643e3647daad641013b489))
* resolve git base ref before diffing, no merge base now exits 3 ([#265](https://github.com/michalschroeder/ci-tui/issues/265)) ([5ec1b74](https://github.com/michalschroeder/ci-tui/commit/5ec1b74ccf3ca9bef96f3ea4454b4793c006613b))
* resolve service containers via docker compose ([#233](https://github.com/michalschroeder/ci-tui/issues/233)) ([e0a10b2](https://github.com/michalschroeder/ci-tui/commit/e0a10b2885c98f33037f2aec0b8052b79e01bd84))
* run checks in their service container ([#231](https://github.com/michalschroeder/ci-tui/issues/231)) ([a265fb3](https://github.com/michalschroeder/ci-tui/commit/a265fb3072801da9124ff990ab0f6decdcae1fe4))
* run group pre_commands in --simple ([#249](https://github.com/michalschroeder/ci-tui/issues/249)) ([a81989e](https://github.com/michalschroeder/ci-tui/commit/a81989eb4e9ffc148fca1680d21b8e86950242ba))
* unique container names per process, skip one-off containers ([#237](https://github.com/michalschroeder/ci-tui/issues/237)) ([771b4ab](https://github.com/michalschroeder/ci-tui/commit/771b4ab42324a6c806381565ed5f583a29940d2c))
* **watch:** tell own writes from user saves by content, not time ([#224](https://github.com/michalschroeder/ci-tui/issues/224)) ([2f87497](https://github.com/michalschroeder/ci-tui/commit/2f874972ff3eb7a411e5a05b9cd11ab0e689bb0b))


### Code Refactoring

* typed docker mode (compose vs plain image) ([#239](https://github.com/michalschroeder/ci-tui/issues/239)) ([5d1ff69](https://github.com/michalschroeder/ci-tui/commit/5d1ff697bdfca5a5bcad57f4b9642270b85fde64))


### Miscellaneous Chores

* set next release to 1.0.0 ([#266](https://github.com/michalschroeder/ci-tui/issues/266)) ([d9caa27](https://github.com/michalschroeder/ci-tui/commit/d9caa273c42850409b08accd414526adabcac2d5))

## [0.6.0](https://github.com/michalschroeder/ci-tui/compare/v0.5.0...v0.6.0) (2026-10-03)


### Features

* add --format json|junit reports and GitHub Actions annotations ([#218](https://github.com/michalschroeder/ci-tui/issues/218)) ([6b7210b](https://github.com/michalschroeder/ci-tui/commit/6b7210b26297190780fd28ff96742014e5e31fdc))
* add --watch mode re-running checks affected by file saves ([#216](https://github.com/michalschroeder/ci-tui/issues/216)) ([c745dd3](https://github.com/michalschroeder/ci-tui/commit/c745dd3b5df12adf33280075dc9a3af2cf8c63c2))
* add triggers.files_filter to drop non-test files from {files} ([#212](https://github.com/michalschroeder/ci-tui/issues/212)) ([7fde586](https://github.com/michalschroeder/ci-tui/commit/7fde58646ddad255500705772c8ba3ce51d89a4a))
* skip checks unchanged since last green run ([#209](https://github.com/michalschroeder/ci-tui/issues/209)) ([dce5b77](https://github.com/michalschroeder/ci-tui/commit/dce5b77899cac01f3a05d6f521c68f0cc6b422a0))
* **ui:** end-of-run notification and --exit-on-finish ([#213](https://github.com/michalschroeder/ci-tui/issues/213)) ([edc2627](https://github.com/michalschroeder/ci-tui/commit/edc26272b60f8c44390156ea5c1f4a15c48273ae))
* **ui:** live elapsed time for running checks ([#214](https://github.com/michalschroeder/ci-tui/issues/214)) ([36eae3a](https://github.com/michalschroeder/ci-tui/commit/36eae3a08a168596f79e964a30e18c41b73966ef))
* verify fixes by re-running the check ([#215](https://github.com/michalschroeder/ci-tui/issues/215)) ([8af2142](https://github.com/michalschroeder/ci-tui/commit/8af214296bbe29d7615edd4b9187759ce82b8217))

## [0.5.0](https://github.com/michalschroeder/ci-tui/compare/v0.4.0...v0.5.0) (2026-09-28)


### Features

* add --only and --group check filters ([#200](https://github.com/michalschroeder/ci-tui/issues/200)) ([72147b0](https://github.com/michalschroeder/ci-tui/commit/72147b04fd54fffd31f54a100bef6daeda9c9c87))
* add --staged mode to check only index files ([#198](https://github.com/michalschroeder/ci-tui/issues/198)) ([81947a2](https://github.com/michalschroeder/ci-tui/commit/81947a2bcf14325a3e273542073973b8aaf1bb13))
* bound parallelism with --jobs and max_parallel ([#204](https://github.com/michalschroeder/ci-tui/issues/204)) ([628e39b](https://github.com/michalschroeder/ci-tui/commit/628e39b9121317ac4b384ce2e0d45f1bffcd740a))
* distinct exit codes ([#203](https://github.com/michalschroeder/ci-tui/issues/203)) ([868c7d0](https://github.com/michalschroeder/ci-tui/commit/868c7d092a5ca817da260cfe588800129ad18a48))
* JSON Schema for config ([#196](https://github.com/michalschroeder/ci-tui/issues/196)) ([fdaa989](https://github.com/michalschroeder/ci-tui/commit/fdaa989efe9a35e43ae28c48c7ef0988ca72fc70))
* **ui:** jump to first failure and highlight error lines ([#201](https://github.com/michalschroeder/ci-tui/issues/201)) ([67ba38c](https://github.com/michalschroeder/ci-tui/commit/67ba38c9f4476e7b3fe4803cfc4b9360956b668e))
* **ui:** NO_COLOR support and small-terminal handling ([#206](https://github.com/michalschroeder/ci-tui/issues/206)) ([8cf8cf3](https://github.com/michalschroeder/ci-tui/commit/8cf8cf31211412f5a62281752968c1b0c8acf470))
* **ui:** open output in $PAGER/$EDITOR and save log ([#207](https://github.com/michalschroeder/ci-tui/issues/207)) ([2143df0](https://github.com/michalschroeder/ci-tui/commit/2143df0d7aac961670c235bc23e3010ae7ab560a))


### Bug Fixes

* clear error when {files} command exceeds arg limit ([#205](https://github.com/michalschroeder/ci-tui/issues/205)) ([9f681e3](https://github.com/michalschroeder/ci-tui/commit/9f681e3dde6249a924f8fb4ceedc18a0393c510a))
* reject --staged with --fix, drop staged files deleted on disk ([#199](https://github.com/michalschroeder/ci-tui/issues/199)) ([2c95fd5](https://github.com/michalschroeder/ci-tui/commit/2c95fd5e2f483acf3150d8bc86d1eff3c76ff2bb))


### Performance Improvements

* batch grep_search test discovery ([#202](https://github.com/michalschroeder/ci-tui/issues/202)) ([4e97a33](https://github.com/michalschroeder/ci-tui/commit/4e97a3372f88c86b2eb2b6548b33c4a2cce85502))


### Documentation

* add ui/external.rs to CLAUDE.md module list ([ae583b0](https://github.com/michalschroeder/ci-tui/commit/ae583b03037371eb200d7d458fa1f3d205d484b7))

## [0.4.0](https://github.com/michalschroeder/ci-tui/compare/v0.3.0...v0.4.0) (2026-09-25)


### Features

* add --list / --dry-run to explain check selection ([#193](https://github.com/michalschroeder/ci-tui/issues/193)) ([0563d2e](https://github.com/michalschroeder/ci-tui/commit/0563d2e1cde8c20b21c1e26c49e95ed7c173992e))
* **ui:** collapsible groups ([#185](https://github.com/michalschroeder/ci-tui/issues/185)) ([41a77f2](https://github.com/michalschroeder/ci-tui/commit/41a77f2df5dc96b6a472629fe176c2ace6ec986d))
* warn when docker container can't see changed files ([#195](https://github.com/michalschroeder/ci-tui/issues/195)) ([ff06711](https://github.com/michalschroeder/ci-tui/commit/ff067115a89416eb2d43043a1002983a8b29aec1))


### Bug Fixes

* **ui:** full-width CPU graph with scale, MEM as gauge ([#194](https://github.com/michalschroeder/ci-tui/issues/194)) ([f96c7be](https://github.com/michalschroeder/ci-tui/commit/f96c7be1f4c6083f8ca18dad48442a6603d0dbc7))
* **ui:** show '? help' shortcut in footer ([#187](https://github.com/michalschroeder/ci-tui/issues/187)) ([167cc5c](https://github.com/michalschroeder/ci-tui/commit/167cc5cf19f6f4bf0ae86404c48fa22e014e167e))


### Documentation

* add ci-tui-setup AI agent skill ([#190](https://github.com/michalschroeder/ci-tui/issues/190)) ([b935db3](https://github.com/michalschroeder/ci-tui/commit/b935db38054ce8285690af13af65bfbc49e99875))

## [0.3.0](https://github.com/michalschroeder/ci-tui/compare/v0.2.0...v0.3.0) (2026-09-25)


### Features

* stream check output live ([#184](https://github.com/michalschroeder/ci-tui/issues/184)) ([1608976](https://github.com/michalschroeder/ci-tui/commit/16089769f4f9317110607cef5edcdaea07890705))
* **ui:** help overlay and navigation keys ([#183](https://github.com/michalschroeder/ci-tui/issues/183)) ([e4ffa0a](https://github.com/michalschroeder/ci-tui/commit/e4ffa0a2110f8fa7d3321300b99f98e7c352fbb8))


### Bug Fixes

* honor compose file name: key for project name ([#182](https://github.com/michalschroeder/ci-tui/issues/182)) ([1de4c23](https://github.com/michalschroeder/ci-tui/commit/1de4c23e15cd60292aaeb24e29f2fc48fc189a20))


### Performance Improvements

* bound stored output size ([#180](https://github.com/michalschroeder/ci-tui/issues/180)) ([fb67e64](https://github.com/michalschroeder/ci-tui/commit/fb67e6485fca2d39c3a19771b21d2a989214c477))
* cache parsed output text instead of re-parsing every frame ([#177](https://github.com/michalschroeder/ci-tui/issues/177)) ([0b9f604](https://github.com/michalschroeder/ci-tui/commit/0b9f6048305baffa7e0ce23f8ea973a8aa1abb90))


### Documentation

* fix path_mapping rule matching description ([#181](https://github.com/michalschroeder/ci-tui/issues/181)) ([8d60d92](https://github.com/michalschroeder/ci-tui/commit/8d60d921b21e2dd1758da9cd61fd9f774455c716))

## [0.2.0](https://github.com/michalschroeder/ci-tui/compare/v0.1.19...v0.2.0) (2026-09-24)


### Features

* --base &lt;ref&gt; override for git change detection ([#175](https://github.com/michalschroeder/ci-tui/issues/175)) ([acad6a2](https://github.com/michalschroeder/ci-tui/commit/acad6a2a84530cc7770665fec3ca8f03aee7fdc6))
* cancel single running check + process/container cleanup ([#174](https://github.com/michalschroeder/ci-tui/issues/174)) ([80c3f2b](https://github.com/michalschroeder/ci-tui/commit/80c3f2b54efa965181b49a7f9dfdfd15de922b09))
* mouse wheel scroll + click-to-select in TUI ([#176](https://github.com/michalschroeder/ci-tui/issues/176)) ([addafbb](https://github.com/michalschroeder/ci-tui/commit/addafbb26c4bd2209aa98879af7a0e2bc4510220))
* per-check timeout ([#173](https://github.com/michalschroeder/ci-tui/issues/173)) ([c716322](https://github.com/michalschroeder/ci-tui/commit/c71632216ecabec6c9d84a88b106203f6c14fb63))


### Bug Fixes

* guard git base ref with --end-of-options, clearer --base errors ([50ed271](https://github.com/michalschroeder/ci-tui/commit/50ed2711d337b0e337eebec524918277032864e0))
* progress message cleared only by its own check result ([#170](https://github.com/michalschroeder/ci-tui/issues/170)) ([e8fd533](https://github.com/michalschroeder/ci-tui/commit/e8fd533611e387336a86114a05fa4d287d68f4d6))
* status message no longer swallows first keypress ([#165](https://github.com/michalschroeder/ci-tui/issues/165)) ([112f2cd](https://github.com/michalschroeder/ci-tui/commit/112f2cd7492be84c22eb381efa9f31fe12cd05c2))
* TUI exits non-zero when checks fail ([#163](https://github.com/michalschroeder/ci-tui/issues/163)) ([63f63db](https://github.com/michalschroeder/ci-tui/commit/63f63dbad9bb7d3360056f5b15b047fb56358cf6))

## [0.1.19](https://github.com/michalschroeder/ci-tui/compare/v0.1.18...v0.1.19) (2026-09-23)


### Features

* add runner: local mode (plan 07) ([#119](https://github.com/michalschroeder/ci-tui/issues/119)) ([1fbd7c6](https://github.com/michalschroeder/ci-tui/commit/1fbd7c6ba85afadd2b04ae6995647a807db7e0e6))
* **cli:** add init and validate subcommands ([#115](https://github.com/michalschroeder/ci-tui/issues/115)) ([adec90d](https://github.com/michalschroeder/ci-tui/commit/adec90d57b190efe13a5ddf554c712f6e6426a0e))


### Bug Fixes

* normalize compose project name; keep --files list on refresh ([#117](https://github.com/michalschroeder/ci-tui/issues/117)) ([80b0a14](https://github.com/michalschroeder/ci-tui/commit/80b0a14298b980af222951f0c03c198d51e05e26))


### Code Refactoring

* **checks:** model CheckToRun.files as CheckFiles enum ([#112](https://github.com/michalschroeder/ci-tui/issues/112)) ([312d413](https://github.com/michalschroeder/ci-tui/commit/312d4132a28c9a9e1ae67627801e618c3bda566b))
* **ui:** TUI architecture cleanup ([#114](https://github.com/michalschroeder/ci-tui/issues/114)) ([18c3672](https://github.com/michalschroeder/ci-tui/commit/18c3672f2a1a5ab7fb9080299b774882a0fc4470))


### Documentation

* add README and MIT OR Apache-2.0 license (plan 08) ([#116](https://github.com/michalschroeder/ci-tui/issues/116)) ([64de0a3](https://github.com/michalschroeder/ci-tui/commit/64de0a3e8b3448a860968b2eef017e7ecd9ed691))
* document test discovery limitations (plan 09) ([#118](https://github.com/michalschroeder/ci-tui/issues/118)) ([a2ef3bc](https://github.com/michalschroeder/ci-tui/commit/a2ef3bc3e83e3cb178d090db67e63dec9cb2711b))

## [0.1.18](https://github.com/michalschroeder/ci-tui/compare/v0.1.17...v0.1.18) (2026-09-08)


### Bug Fixes

* config module & small independent defect sweep ([#95](https://github.com/michalschroeder/ci-tui/issues/95)) ([1e38aac](https://github.com/michalschroeder/ci-tui/commit/1e38aac232529818cfa1f8d98cfc6347179f6b1f))
* **deps:** update rust crate base64 to 0.23 ([#102](https://github.com/michalschroeder/ci-tui/issues/102)) ([5607137](https://github.com/michalschroeder/ci-tui/commit/5607137568310f5b99e363c8841c103c4fa866b7))
* **ui:** 5 TUI bug fixes (scroll clamp, failed filter, quit, fix-all, retry) ([#97](https://github.com/michalschroeder/ci-tui/issues/97)) ([4898a6c](https://github.com/michalschroeder/ci-tui/commit/4898a6cca375cdd19c08b276b1e624e75b28c161))

## [0.1.17](https://github.com/michalschroeder/ci-tui/compare/v0.1.16...v0.1.17) (2026-06-28)


### Bug Fixes

* **deps:** update rust crate mockall to 0.15 ([#87](https://github.com/michalschroeder/ci-tui/issues/87)) ([1d9ebe2](https://github.com/michalschroeder/ci-tui/commit/1d9ebe20d7b81dcbf3bc47113b926b0b26b6ac04))

## [0.1.16](https://github.com/michalschroeder/ci-tui/compare/v0.1.15...v0.1.16) (2026-05-26)


### Bug Fixes

* **deps:** update rust crate sysinfo to 0.39 ([#71](https://github.com/michalschroeder/ci-tui/issues/71)) ([14c57ba](https://github.com/michalschroeder/ci-tui/commit/14c57bacc746034eb0dd02742e681eaee9aa5d43))


### Code Refactoring

* route fix.rs + simple.rs through CommandExecutor ([#68](https://github.com/michalschroeder/ci-tui/issues/68)) ([82addf1](https://github.com/michalschroeder/ci-tui/commit/82addf1b7fa3c7267a16bddb85bdccb35616aa15))
* **test_discovery:** inject ProcessRunner into grep_search ([#70](https://github.com/michalschroeder/ci-tui/issues/70)) ([5fd6b4a](https://github.com/michalschroeder/ci-tui/commit/5fd6b4a82dea89781db28799b3f12b5481cf880b))

## [0.1.15](https://github.com/michalschroeder/ci-tui/compare/v0.1.14...v0.1.15) (2026-04-23)


### Features

* add host mode for pre-commands ([#60](https://github.com/michalschroeder/ci-tui/issues/60)) ([e605121](https://github.com/michalschroeder/ci-tui/commit/e605121b64682d0cb09751cabeaac42e07854fc7))
* **config:** validate regex at load + deterministic pattern handling ([#63](https://github.com/michalschroeder/ci-tui/issues/63)) ([0ba872d](https://github.com/michalschroeder/ci-tui/commit/0ba872db2d0e9a66ef68364380d51a4ce7509d8f))
* **git:** include untracked files in change detection ([#64](https://github.com/michalschroeder/ci-tui/issues/64)) ([f450433](https://github.com/michalschroeder/ci-tui/commit/f450433895238e4c8867e9e0c7e1f774ee636c2f))


### Bug Fixes

* **git:** correct diff semantics for changed-file detection ([#62](https://github.com/michalschroeder/ci-tui/issues/62)) ([935b797](https://github.com/michalschroeder/ci-tui/commit/935b797313c68337e6773af2ab52412b6a13ac04))


### Documentation

* spec for correct git diff semantics ([fcb4d07](https://github.com/michalschroeder/ci-tui/commit/fcb4d0746476a830afc74cab20a885d29caaf868))

## [0.1.14](https://github.com/michalschroeder/ci-tui/compare/v0.1.13...v0.1.14) (2026-03-19)


### Features

* add --files CLI arg to bypass git change detection ([fc3666a](https://github.com/michalschroeder/ci-tui/commit/fc3666a0b08447662da8a3028e8906cc5bfe3650))
* add --files CLI arg to bypass git detection ([#47](https://github.com/michalschroeder/ci-tui/issues/47)) ([850d605](https://github.com/michalschroeder/ci-tui/commit/850d605fb62823e55d190a5d0cd6ce4545592e1e))


### Documentation

* update CLAUDE.md architecture section ([fe2508d](https://github.com/michalschroeder/ci-tui/commit/fe2508d0bc0adae54dba5111a4468e2975f502e7))
* update CLAUDE.md architecture section ([#49](https://github.com/michalschroeder/ci-tui/issues/49)) ([acdddbe](https://github.com/michalschroeder/ci-tui/commit/acdddbe1cd5712ae41c04f4bc0968257d70cf039))

## [0.1.13](https://github.com/michalschroeder/ci-tui/compare/v0.1.12...v0.1.13) (2026-02-10)


### Features

* **07-01:** create utils module infrastructure with time formatting ([5880941](https://github.com/michalschroeder/ci-tui/commit/5880941c445a36343652b0051a3fba4a0ae75e6f))


### Bug Fixes

* **08-01:** resolve excessive nesting and lint priority issues ([ca2f911](https://github.com/michalschroeder/ci-tui/commit/ca2f91125072cc23c4785c92c929e71381595376))
* **08-02:** reduce process_triggered_check parameter count ([fb73dba](https://github.com/michalschroeder/ci-tui/commit/fb73dbac1f43051cf219cbab12fdd0844c60fe51))
* **ui:** restore terminal using backend's stdout handle before printing summary ([bca160b](https://github.com/michalschroeder/ci-tui/commit/bca160b1d4a77b8ac1188761f31ca335975f0938))


### Code Refactoring

* **07-01:** migrate dashboard.rs to use utils::time::format ([c375557](https://github.com/michalschroeder/ci-tui/commit/c375557a001451fcf73901bd8dca56f33b3ae5ca))
* **07-02:** migrate docker utilities to utils module ([f5aadf3](https://github.com/michalschroeder/ci-tui/commit/f5aadf30b73325fec4e750410d2a922622dafa85))
* **07-02:** migrate time formatting to utils module ([91e7df1](https://github.com/michalschroeder/ci-tui/commit/91e7df175b7efe09758e685b2e759d79861c27b7))
* **08-02:** extract helper functions from determine_checks() ([ae60421](https://github.com/michalschroeder/ci-tui/commit/ae60421674945aa785449aabf1f9e69525374042))
* fix clippy issues ([b0e4828](https://github.com/michalschroeder/ci-tui/commit/b0e4828a4b2443931e577fdf8eee58ffa7ee53d9))
* **simple:** show full checks output in simple mode ([a77d5bb](https://github.com/michalschroeder/ci-tui/commit/a77d5bb2953a865b41ba92b85b6fc1d6dd98814c))


### Documentation

* **07-02:** complete code deduplication plan ([f8b2f21](https://github.com/michalschroeder/ci-tui/commit/f8b2f2131f4fcb910b3f52a5cbacad3e7f39c5c6))
* **08-01:** complete complexity lints and characterization tests plan ([d5df03d](https://github.com/michalschroeder/ci-tui/commit/d5df03de2bd915a76cdfaae05ad5c1215804d848))
* **08-02:** complete code deduplication plan ([035e3eb](https://github.com/michalschroeder/ci-tui/commit/035e3eb69f37d118d6285e370bab4c70784b3197))
* **09-02:** update project state after simple/fix test coverage ([cd1e92d](https://github.com/michalschroeder/ci-tui/commit/cd1e92dd5587ecae3576014424c02f4512287968))
* **09:** update roadmap with Phase 9 plan structure ([5374fc3](https://github.com/michalschroeder/ci-tui/commit/5374fc3acc5ca0969214ef46120c97cd523f5591))
* change time format example to `ignore` code block ([a0e6bee](https://github.com/michalschroeder/ci-tui/commit/a0e6beeabc49d3a6c52fce206babdb32101e1998))
* **phase-7:** complete code deduplication phase ([80085fa](https://github.com/michalschroeder/ci-tui/commit/80085fae522896d701c5a808aa1c0653f0f37acb))
* **phase-8:** complete complexity reduction phase ([1936a8e](https://github.com/michalschroeder/ci-tui/commit/1936a8e7b7d5e16782d2a9975fe165ccde315599))
* **phase-9:** complete test coverage expansion phase ([78c1dea](https://github.com/michalschroeder/ci-tui/commit/78c1dea47f61b13f4f9c292dde0361325d67c00e))
* update CLAUDE.md validation workflow with make targets ([65bd075](https://github.com/michalschroeder/ci-tui/commit/65bd0757d73f19a112ce0d5fae4a6b6cf74dfa73))

## [0.1.12](https://github.com/michalschroeder/ci-tui/compare/v0.1.11...v0.1.12) (2026-01-29)


### Features

* **06-01:** create ConfigBuilder and CheckBuilder test fixtures ([fa91046](https://github.com/michalschroeder/ci-tui/commit/fa91046d299d3f1c260b41529d5047d4d92a8cba))
* **06-02:** migrate config.rs tests to use inline ConfigBuilder ([bc029fe](https://github.com/michalschroeder/ci-tui/commit/bc029fe38241fcfdf7c3ed6a075538855aa8df26))
* **06-03:** migrate checks.rs tests to structured config fixture ([a94f1d5](https://github.com/michalschroeder/ci-tui/commit/a94f1d5e5675baf68491483fc48527e94f7f2e28))
* **06-03:** migrate widget tests to use fixture ([dd62279](https://github.com/michalschroeder/ci-tui/commit/dd622795b0ed259ebc4116ba9e1db9997838f3f0))


### Bug Fixes

* **06-02:** make compiled_ignore_patterns accessible to tests ([df6355e](https://github.com/michalschroeder/ci-tui/commit/df6355e40f993177f10b49e33ff2a0477d599cb9))
* add CiConfig constructor for test fixture compatibility ([dd737c6](https://github.com/michalschroeder/ci-tui/commit/dd737c667a9d52216a8ddbdce23c343d89a45043))
* config tui ([8f67a2d](https://github.com/michalschroeder/ci-tui/commit/8f67a2d4700b4e1d2a76650123e09625474b1591))
* **test:** suppress unused import warning in common module ([e047029](https://github.com/michalschroeder/ci-tui/commit/e047029776364933454df8aac68bf9414c7cd82a))


### Code Refactoring

* **test:** re-export runner types in common module ([12e40eb](https://github.com/michalschroeder/ci-tui/commit/12e40eb1cc04d5c4c53b5902f0a63853e6f0a812))


### Documentation

* **06-01:** document test fixture usage in CLAUDE.md ([18b2203](https://github.com/michalschroeder/ci-tui/commit/18b22039b00d938f790b8bb908b3d3d315601f2e))
* **06-02:** complete plan 06-02 summary and state update ([42c6572](https://github.com/michalschroeder/ci-tui/commit/42c65728aa0e347641590972d50fa00a3a170614))
* **06-03:** complete Phase 6 with SUMMARY and STATE updates ([3db4498](https://github.com/michalschroeder/ci-tui/commit/3db4498a798c8349124ca787910b5e3b129d7515))
* **06-04:** add edge case comments to checks.rs inline YAML tests ([a0877c3](https://github.com/michalschroeder/ci-tui/commit/a0877c305a5618df085322c75edd7e2a696c7792))
* **06-04:** add edge case comments to config.rs inline YAML tests ([33440a3](https://github.com/michalschroeder/ci-tui/commit/33440a3a3c1ae75e32d0159900d0de402f37667a))
* **06-04:** document test fixture architecture in CLAUDE.md ([0cec43b](https://github.com/michalschroeder/ci-tui/commit/0cec43be89fc483413192073e5d33776bb8fe41b))
* **06:** complete test infrastructure consolidation phase ([8c7fe53](https://github.com/michalschroeder/ci-tui/commit/8c7fe53475e547c3d349f65c07a7df8df699525e))
* **06:** update roadmap for gap closure plan ([85d5746](https://github.com/michalschroeder/ci-tui/commit/85d574670c4499dd6e4018b9e2cc9fc9856eacd2))
* **06:** update roadmap with Phase 6 plans ([8ed14ac](https://github.com/michalschroeder/ci-tui/commit/8ed14ac4dc73bb8163136fa8f62f9ef36fd18aff))
* complete v2.0 cleanup research ([0b87b80](https://github.com/michalschroeder/ci-tui/commit/0b87b80f59b35a6a88a9b0e810cabd1973d6158f))
* create milestone v2.0 roadmap (4 phases) ([f4a40a3](https://github.com/michalschroeder/ci-tui/commit/f4a40a385f3c0039bac190e6051e2d886ae0cab7))
* define milestone v2.0 requirements ([ab3d24a](https://github.com/michalschroeder/ci-tui/commit/ab3d24a80f2e68da06c02d2bdca7906a6a3f195a))
* start milestone v2.0 Comprehensive Cleanup ([b5e8634](https://github.com/michalschroeder/ci-tui/commit/b5e8634cc5fa65e069a8b7a6754cb4480151252b))

## [0.1.11](https://github.com/michalschroeder/ci-tui/compare/v0.1.10...v0.1.11) (2026-01-28)


### Features

* add configurable shell option for Alpine container compatibility ([b453fcd](https://github.com/michalschroeder/ci-tui/commit/b453fcdb1e3a3094114b3795223eb5497919d2a2))
* add configurable shell option for Alpine container compatibility ([#28](https://github.com/michalschroeder/ci-tui/issues/28)) ([0c84689](https://github.com/michalschroeder/ci-tui/commit/0c846895ddbb730b3c9fe372ee61c5547cacc269))

## [0.1.10](https://github.com/michalschroeder/ci-tui/compare/v0.1.9...v0.1.10) (2026-01-25)


### Documentation

* add Release Please versioning section to CLAUDE.md ([7558f9f](https://github.com/michalschroeder/ci-tui/commit/7558f9fd59cf0a9f68e50c76573a9e6e26de4223))

## [0.1.9](https://github.com/michalschroeder/ci-tui/compare/v0.1.8...v0.1.9) (2026-01-25)


### Features

* **04-02:** add CommandExecutor trait and refactor runner.rs ([fc2c933](https://github.com/michalschroeder/ci-tui/commit/fc2c933e7a11ccd835657fa34f3bb30deb595e76))
* **05-01:** add AppMessage enum and App::update() method ([19b8e0f](https://github.com/michalschroeder/ci-tui/commit/19b8e0f95207686751195ef9574ce0f0cadd4d15))
* **05-02:** add test helper for creating App with known state ([81c23af](https://github.com/michalschroeder/ci-tui/commit/81c23af6fa19958dd4a4bc7ffdf1d10c175a9ce3))
* **05-04:** make dashboard module public for widget tests ([8b1717f](https://github.com/michalschroeder/ci-tui/commit/8b1717f1af0e7ee522e98e7b6a9e791947ff89a5))


### Bug Fixes

* **05-03:** fix test compilation errors ([d62f99e](https://github.com/michalschroeder/ci-tui/commit/d62f99e672360d4d1c0d84834118b798540800d7))
* **05-03:** make app module public and fix test dead_code warnings ([b56796b](https://github.com/michalschroeder/ci-tui/commit/b56796baab02cdd47cc0aab34c8f051cd30aeb5a))
* **05-04:** remove unused import and fix deprecated buffer.get() calls ([fad5b9b](https://github.com/michalschroeder/ci-tui/commit/fad5b9b39d46f2726e0170ca7b3c11ad9f7fc848))
* **05-05:** fix widget test to check all checkmarks not just first ([3a50070](https://github.com/michalschroeder/ci-tui/commit/3a5007031f6497516c7fe684d3b51714dc4cbf08))
* **deps:** update rust crate sysinfo to 0.38 ([2039095](https://github.com/michalschroeder/ci-tui/commit/20390955fde64f1a7a1d86e334713ea32559439f))
* **deps:** update rust crate sysinfo to 0.38 ([#22](https://github.com/michalschroeder/ci-tui/issues/22)) ([e540d00](https://github.com/michalschroeder/ci-tui/commit/e540d00bd90b55341e446f09f29b2db4fd88e97d))


### Code Refactoring

* **04-01:** add GitExecutor trait and refactor git.rs ([999db00](https://github.com/michalschroeder/ci-tui/commit/999db00cd2e642282f93ce3a0063afa98b3a4816))
* **05-01:** use AppMessage dispatch in mod.rs event loop ([08c986e](https://github.com/michalschroeder/ci-tui/commit/08c986ee26aaf848eb3503251a894c00e096e42f))


### Documentation

* **04-02:** complete CommandExecutor trait plan ([fafd0d5](https://github.com/michalschroeder/ci-tui/commit/fafd0d572d239cfff0806e7f725e5963404c0046))
* **05-01:** complete TEA-lite state management plan ([382f53d](https://github.com/michalschroeder/ci-tui/commit/382f53db8bdc620e6a341dde93f5dbcf58a94308))
* **05-03:** complete panic hook verification and coverage milestone ([e1b74d1](https://github.com/michalschroeder/ci-tui/commit/e1b74d1cc44a4155d714a4210c78f7b600c57eef))
* **05-03:** mark Phase 5 as complete ([161bbc0](https://github.com/michalschroeder/ci-tui/commit/161bbc02b75cf174078e32672fd708218c570115))
* **05-04:** complete widget tests plan ([2036014](https://github.com/michalschroeder/ci-tui/commit/203601454e245755282d585d94a271652bf01374))
* **05-05:** generate HTML coverage report ([0f005c7](https://github.com/michalschroeder/ci-tui/commit/0f005c7cfc4b5a7a58dc18c2a247c11ed639b789))
* **05-05:** update STATE.md with plan 05-05 completion ([f9f8c79](https://github.com/michalschroeder/ci-tui/commit/f9f8c7902b1300591e6c2d5224086451a6bc20b4))
* **05:** complete Widget Tests & Architecture phase ([7980c98](https://github.com/michalschroeder/ci-tui/commit/7980c9875b0020da7a416b16ad23618d32ca498b))
* **phase-4:** complete mock-based-tests phase ([8fab84d](https://github.com/michalschroeder/ci-tui/commit/8fab84d6f1df5a03b8dc5d95291ba1dcfa87e84c))
* remove unnecessary `-it` flags from Docker commands in CLAUDE.md ([be60d64](https://github.com/michalschroeder/ci-tui/commit/be60d640104fed8cb013a5dcaaa795c27b17346c))

## [0.1.8](https://github.com/michalschroeder/ci-tui/compare/v0.1.7...v0.1.8) (2026-01-24)


### Features

* **02-01:** configure Clippy lints in Cargo.toml ([8745713](https://github.com/michalschroeder/ci-tui/commit/87457139ea0c675111edfd65a5151b489e2ead40))
* **quick-021:** replace Laravel example with Symfony example ([b0f55e3](https://github.com/michalschroeder/ci-tui/commit/b0f55e3b4416b44139add6db9eaa9d92ad169c97))


### Bug Fixes

* **02-02:** replace production unwrap calls with proper Option handling ([e8e8d2f](https://github.com/michalschroeder/ci-tui/commit/e8e8d2fee5a5d17311e563f04db8c5b8548c6f6d))
* **test-discovery:** add missing path argument to grep command ([b62ce7c](https://github.com/michalschroeder/ci-tui/commit/b62ce7cae829e789bc256e6b3087876f3dce0cbf))
* **test-discovery:** strip ./ prefix from grep output and fix test conflicts ([a84061f](https://github.com/michalschroeder/ci-tui/commit/a84061fa6b6be5aa5398f79a41147f2ce67e496c))


### Documentation

* **02-02:** add comprehensive module and public API documentation ([4f4f8cf](https://github.com/michalschroeder/ci-tui/commit/4f4f8cf8c8997eacd5463806f11d59bfb3563315))
* **03-01:** complete checks.rs unit test coverage plan ([c32f319](https://github.com/michalschroeder/ci-tui/commit/c32f319ffe234e8b88561ae2fd317b09233d190a))
* **phase-2:** complete Code Quality Baseline phase ([3b9e3eb](https://github.com/michalschroeder/ci-tui/commit/3b9e3ebc83c0e5cdb6e16be1030409ad44a65390))
* **phase-3:** complete Unit Test Coverage phase ([9f60d96](https://github.com/michalschroeder/ci-tui/commit/9f60d96af78ef808503e9dce9b196a6f656ebf71))
* **quick-020:** complete config documentation plan ([2f3a63b](https://github.com/michalschroeder/ci-tui/commit/2f3a63bb19b0cf4fc14ef5516a56faf42247c7cc))
* **quick-020:** create comprehensive configuration reference ([acc7562](https://github.com/michalschroeder/ci-tui/commit/acc7562eec5145c7f2387c8f73580750deff3d15))
* **quick-020:** create PHP Laravel example config ([f2a276b](https://github.com/michalschroeder/ci-tui/commit/f2a276b04a3a73a859aef8a03d47620c5bec4935))
* **quick-021:** complete Replace Laravel example with Symfony example task ([d6e923f](https://github.com/michalschroeder/ci-tui/commit/d6e923f949194815c5fa3c5c2c06d4db8de9b339))
* **quick-021:** update documentation to reference Symfony example ([e760c38](https://github.com/michalschroeder/ci-tui/commit/e760c381f584e2f58ef45bad4486b8e342681773))
* **quick-022:** add grep_search tests for test discovery ([d0fff92](https://github.com/michalschroeder/ci-tui/commit/d0fff928dfeeb609c75ea8c9a37648d86177fcc1))
* **quick-023:** fix grep_search missing path argument ([99f7188](https://github.com/michalschroeder/ci-tui/commit/99f71880b347a1d5f6e38dbe7256fa2180a036f4))

## [0.1.7](https://github.com/michalschroeder/ci-tui/compare/v0.1.6...v0.1.7) (2026-01-23)


### Features

* **quick-018:** deduplicate matched files in determine_checks ([5544e71](https://github.com/michalschroeder/ci-tui/commit/5544e71af8f204dd6ccfaa03e6d46fe2383fbe93))
* **quick-019:** add --fix CLI argument and fix mode module ([c4c47f5](https://github.com/michalschroeder/ci-tui/commit/c4c47f5a0ff49fd82291d45d1219a5bd45151bc4))


### Documentation

* **CLAUDE:** add --fix workflow and failure handling instructions ([13842c3](https://github.com/michalschroeder/ci-tui/commit/13842c3d33cc41a999d093e938fd3c23ab22acb8))
* **CLAUDE:** update validation instructions to use ci-tui ([7c46cd1](https://github.com/michalschroeder/ci-tui/commit/7c46cd195a7b81f6092324676957ef0627318049))
* **quick-018:** complete TDD test for duplicate detection task ([06ded34](https://github.com/michalschroeder/ci-tui/commit/06ded34b38d24e23855ca1dbc4a0d1efb2d97830))
* **quick-019:** complete add --fix parameter task ([145bc72](https://github.com/michalschroeder/ci-tui/commit/145bc7243215e7648f08a38c1579a25f0a954ef2))

## [0.1.6](https://github.com/michalschroeder/ci-tui/compare/v0.1.5...v0.1.6) (2026-01-23)


### Bug Fixes

* **checks:** skip test discovery fallback when {files} placeholder used ([f01005f](https://github.com/michalschroeder/ci-tui/commit/f01005f67ac5a83249968ff6be69de41770f9f52))

## [0.1.5](https://github.com/michalschroeder/ci-tui/compare/v0.1.4...v0.1.5) (2026-01-23)


### Performance Improvements

* **ci:** optimize Docker builds with native ARM64 runners ([2c9be2a](https://github.com/michalschroeder/ci-tui/commit/2c9be2ae3a8987a9b105bf423e122617a94ddd6f))
* **ci:** remove Docker build from CI workflow ([665ce77](https://github.com/michalschroeder/ci-tui/commit/665ce77ebbf3bd2f4e319ec05ee443c55efa446d))


### Documentation

* **quick-017:** update STATE.md for Docker build optimization ([6a9f4e6](https://github.com/michalschroeder/ci-tui/commit/6a9f4e61d8d88275e2ce4441e3a260641674a240))

## [0.1.4](https://github.com/michalschroeder/ci-tui/compare/v0.1.3...v0.1.4) (2026-01-23)


### Features

* **quick-016:** add skipped_no_files detection in checks.rs ([5ff2006](https://github.com/michalschroeder/ci-tui/commit/5ff20061ae9711f6d7276dc50c5c955db0c551c6))
* **quick-016:** initialize skipped checks in UI with proper status ([eec3e13](https://github.com/michalschroeder/ci-tui/commit/eec3e13593dff175176d3409b709f90b671295b2))


### Bug Fixes

* **ci:** chain release workflow from release-please ([186e682](https://github.com/michalschroeder/ci-tui/commit/186e68261f83feebd716fba279c8452b36254cb0))


### Documentation

* **quick-016:** update STATE.md after completing quick task 016 ([7f00380](https://github.com/michalschroeder/ci-tui/commit/7f00380dd22d671e037f69a9bcf27d8b4e0d16e0))

## [0.1.3](https://github.com/michalschroeder/ci-tui/compare/v0.1.2...v0.1.3) (2026-01-23)


### Bug Fixes

* **ci:** add checkout and explicit token to release-please ([bf29607](https://github.com/michalschroeder/ci-tui/commit/bf296073d22689bedc71427cb489af92b19a7c31))
* **ci:** trigger release build on GitHub release event ([3f96b58](https://github.com/michalschroeder/ci-tui/commit/3f96b58af2885e547b1da34ae10be34b7bc52b70))

## [0.1.2](https://github.com/michalschroeder/ci-tui/compare/v0.1.1...v0.1.2) (2026-01-23)


### Bug Fixes

* **ci:** trigger release-please only after CI passes ([4d2cf04](https://github.com/michalschroeder/ci-tui/commit/4d2cf04c2dae5d652cbcff3c0be4a5ad19e36def))

## [0.1.1](https://github.com/michalschroeder/ci-tui/compare/v0.1.0...v0.1.1) (2026-01-23)


### Features

* **002:** display version in TUI footer ([dc4016f](https://github.com/michalschroeder/ci-tui/commit/dc4016f1ce66065b73f0442bacb589e6d955e6a7))
* **01-03:** create GitHub Actions CI workflow ([c87b548](https://github.com/michalschroeder/ci-tui/commit/c87b5488c8c2056c773cdb9d9403f4737961b4e9))
* **config:** add per-check container override support ([5498182](https://github.com/michalschroeder/ci-tui/commit/54981826f1a9a3097fc591daa7eaf03213ec7209))
* **config:** expand environment variables in volume_mount ([738fc49](https://github.com/michalschroeder/ci-tui/commit/738fc495ce7d34d6bb883a1095fce4c6b6cc1b82))
* **docker:** add dev stage with pre-installed Rust tooling ([0093d8b](https://github.com/michalschroeder/ci-tui/commit/0093d8b4bc34670762e501b0979b56ca223f5a40))
* **docker:** remove docker-compose from runtime image ([76ac35b](https://github.com/michalschroeder/ci-tui/commit/76ac35b8ef3adcf8aa28572fe4b28afc665e4ee9))
* **quick-005:** add time to build datetime display ([255aeec](https://github.com/michalschroeder/ci-tui/commit/255aeececf1204e713b295592b42c07b19153914))
* **quick-006:** add git refresh to r-hotkey before retry ([c02b7fe](https://github.com/michalschroeder/ci-tui/commit/c02b7fe800349e5b707aa09b67ea27d39402041a))
* **quick-007:** remove '+N more' text from Files section, use 'e' to expand ([a6a2498](https://github.com/michalschroeder/ci-tui/commit/a6a2498f432453b486aeaf5bc40b8c1c0e23fc87))
* **quick-009:** add container name support to DockerConfig ([72e3a88](https://github.com/michalschroeder/ci-tui/commit/72e3a88211b0e82090af96e3c6311b9ed80d7032))
* **quick-009:** replace docker compose exec with docker exec/run ([9b73d4c](https://github.com/michalschroeder/ci-tui/commit/9b73d4cea0dcbfbb1173029fb5d8b46a5c795831))
* **quick-009:** update simple.rs to use docker exec/run ([a3859bf](https://github.com/michalschroeder/ci-tui/commit/a3859bf2ab852f8a4b57c343512669852816faa8))
* **quick-011:** create ci-tui.yaml self-hosting config ([e42634c](https://github.com/michalschroeder/ci-tui/commit/e42634c31aab04f1dc4f23c11dabce8b2272fcd5))
* **quick-011:** extend DockerConfig with standalone run fields ([78c32e2](https://github.com/michalschroeder/ci-tui/commit/78c32e2f389faf40e627c0134153e0ab2ca9db8e))
* **quick-011:** update build_docker_run_command to use DockerConfig fields ([295746e](https://github.com/michalschroeder/ci-tui/commit/295746e01e6994855c6dc0b1e3e45201adc10047))
* **quick-012:** add scroll position indicator to output panel titles ([8840214](https://github.com/michalschroeder/ci-tui/commit/88402143313c51eb83528575c9f03235f5e90696))
* **quick-012:** fix output scroll bounds with dynamic visible lines ([1ef7a34](https://github.com/michalschroeder/ci-tui/commit/1ef7a3402379f264e0ca0d213fa05ada70e6af00))
* **quick-013:** add deny_unknown_fields to all config structs ([f66485a](https://github.com/michalschroeder/ci-tui/commit/f66485aad5f20746f5466974d1e47d4911cbede2))
* **quick-014:** add CD workflow for Docker image publishing ([9589c5e](https://github.com/michalschroeder/ci-tui/commit/9589c5e4c24b8182c0a4db6d470fe6e18cac5227))
* **quick-014:** add Docker build verification to CI workflow ([a3be1b1](https://github.com/michalschroeder/ci-tui/commit/a3be1b105c597ccdc1b85aece1db5567d10ef67e))
* **quick-015:** add Release Please for automated releases ([80b6ec6](https://github.com/michalschroeder/ci-tui/commit/80b6ec665eb59a30a0c9c2ca970af5ec5dcd7d79))


### Bug Fixes

* **01-02:** add missing UI constants ([41c4f58](https://github.com/michalschroeder/ci-tui/commit/41c4f58fb56f596df44c319fe491a9db22a3157a))
* **01:** revise plans based on checker feedback ([768172a](https://github.com/michalschroeder/ci-tui/commit/768172aa6771e6b1b05191c0b870076ce4d34161))
* **build:** pass git hash and date as Docker build args ([8c5ebab](https://github.com/michalschroeder/ci-tui/commit/8c5ebabfeab685a29b7b9ecffc9d99caebcc6b09))
* **config:** resolve "." path to actual directory name ([907ba80](https://github.com/michalschroeder/ci-tui/commit/907ba80afaf4f1fda2d51576cd3ce0fcd959587c))
* **deps:** update rust crate crossterm to 0.29 ([67d0d34](https://github.com/michalschroeder/ci-tui/commit/67d0d341cb468facc8aea5f7484a14fad94a2dd8))
* **deps:** update rust crate crossterm to 0.29 ([88916fd](https://github.com/michalschroeder/ci-tui/commit/88916fd044c2cfd5c8f39f733fad0d5194e405db))
* **deps:** update rust crate sysinfo to 0.37 ([ec03306](https://github.com/michalschroeder/ci-tui/commit/ec033065617e7d9006d18bf465dbc8588ce59ef9))
* **deps:** update rust crate sysinfo to 0.37 ([a564532](https://github.com/michalschroeder/ci-tui/commit/a564532f1204efc174fc6ea5fb642cea361b0086))
* **dockerfile:** correct OCI image source label ([ed4a4f3](https://github.com/michalschroeder/ci-tui/commit/ed4a4f3951f5b796e21f52f0fde0b7fa6308d8b6))
* **makefile:** quote BUILD_DATE arg to handle spaces in timestamp ([6446638](https://github.com/michalschroeder/ci-tui/commit/6446638bf7cef5e4126718a0bb66e7bf0bcb2fc3))
* **makefile:** run cargo commands in Docker for local development ([3bae049](https://github.com/michalschroeder/ci-tui/commit/3bae049f6521fb08e8fc6cccc41ed7406feedda5))
* **quick-004:** filter pre-commands when StatusFilter::Failed is active ([171fa5c](https://github.com/michalschroeder/ci-tui/commit/171fa5c6c889007af5fa8b24ef06512e4f309f9e))


### Code Refactoring

* apply rustfmt formatting across codebase ([649e4c5](https://github.com/michalschroeder/ci-tui/commit/649e4c5cf57579354b0331167472e4d025ba7fdc))
* **config:** simplify checks and use custom dev container ([99093af](https://github.com/michalschroeder/ci-tui/commit/99093af3208e494298c0f287c0455f962c4cb9e3))
* **docker:** pass DockerConfig instead of container_name string ([62679a0](https://github.com/michalschroeder/ci-tui/commit/62679a0d0646393edb3edb5e376d5378089a06b0))
* **makefile:** extract DOCKER_BUILD variable to reduce duplication ([08b3513](https://github.com/michalschroeder/ci-tui/commit/08b3513b62e3be692425a7aa7929d89672ae99bd))
* **quick-001:** reorganize Makefile with consistent local cargo approach ([e406114](https://github.com/michalschroeder/ci-tui/commit/e406114d66772977ab136890d5e114b2988ef925))
* **test:** fix formatting in config test assertion ([3becdf1](https://github.com/michalschroeder/ci-tui/commit/3becdf18f08b1ba2a2cf5574b585a373cfee295e))
* use `&Path` instead of `&PathBuf` for function parameters ([59f0bc4](https://github.com/michalschroeder/ci-tui/commit/59f0bc40cb6b88aa7c18d68ebb7ed700bf2a7a66))


### Documentation

* **002:** complete version display quick task ([459ec3c](https://github.com/michalschroeder/ci-tui/commit/459ec3c9d90b6a76bec734e0fcfdafc9720ebc5f))
* **003:** add quick task plan ([07f8288](https://github.com/michalschroeder/ci-tui/commit/07f8288e2aca16e712482b8e5d23248ce1b09488))
* **003:** complete remove unused run.sh quick task ([2da3ab9](https://github.com/michalschroeder/ci-tui/commit/2da3ab922dec032e4131a9f6de7c6a29e4110747))
* **01-01:** complete Responsive Event Loop plan ([8586816](https://github.com/michalschroeder/ci-tui/commit/8586816219218e88a1db9719d7697bb4bc2aa9aa))
* **01-02:** complete Testing Infrastructure plan ([16e8ab0](https://github.com/michalschroeder/ci-tui/commit/16e8ab06f2ce8e8d19965a11bd83c048d77e2d55))
* **01-03:** complete CI Pipeline plan ([1d07fb3](https://github.com/michalschroeder/ci-tui/commit/1d07fb3c708c7a081d28a73d0040f8d6fe6f5343))
* **01:** complete Foundation phase ([b6a81da](https://github.com/michalschroeder/ci-tui/commit/b6a81da629a3768276b8532cbea7ab7467481351))
* **01:** create phase 1 plan ([065317b](https://github.com/michalschroeder/ci-tui/commit/065317b6195faa84477ef26d2be1dae216c2ecaf))
* **01:** research phase domain ([2fb2c01](https://github.com/michalschroeder/ci-tui/commit/2fb2c0150d59938a2ef6e1c12bfa44d682ac1da8))
* archive completed quick tasks 001-003 ([908f083](https://github.com/michalschroeder/ci-tui/commit/908f083643f34f9e3c1a51738de3a298f22c7b2b))
* complete project research ([c98ad6c](https://github.com/michalschroeder/ci-tui/commit/c98ad6c7ea6e5537442afc9ea88fffedb5d94140))
* create roadmap (5 phases) ([1c4a97a](https://github.com/michalschroeder/ci-tui/commit/1c4a97a9034986d6d5957889f63f9530a217a104))
* define v1 requirements ([331d7b7](https://github.com/michalschroeder/ci-tui/commit/331d7b7a887745c3cbbd4d9cb6d775c832df5d1f))
* initialize project ([913dc77](https://github.com/michalschroeder/ci-tui/commit/913dc7786a0fc66485fc59bbe9037b51db1c18f9))
* map existing codebase ([5b9fa1a](https://github.com/michalschroeder/ci-tui/commit/5b9fa1af603bae7b936761251fe988546bfd4a36))
* **quick-001:** archive plan for Docker image optimization ([d73bafc](https://github.com/michalschroeder/ci-tui/commit/d73bafc75b4b2660795a0028ba114329c76029f8))
* **quick-001:** complete Docker build optimization plan ([390c484](https://github.com/michalschroeder/ci-tui/commit/390c484e73b0a0798611fae813c806cc8fbafc1a))
* **quick-001:** complete Makefile refactor task ([b961357](https://github.com/michalschroeder/ci-tui/commit/b96135789ab25ef133d49bb985f2a4613f1ad014))
* **quick-001:** Refactor Makefile for consistent cargo approach ([30f9aa3](https://github.com/michalschroeder/ci-tui/commit/30f9aa333b874a31fdad21454e18d6c634639ca2))
* **quick-004:** add planning artifact ([da7cb58](https://github.com/michalschroeder/ci-tui/commit/da7cb58be924ad4374f7369e16c9fd736496cf80))
* **quick-004:** complete fix f-hotkey plan ([805f880](https://github.com/michalschroeder/ci-tui/commit/805f880ce867e5ee0f3574167268c467ed2ddf9f))
* **quick-005:** archive show full datetime in build footer plan ([3f0a63b](https://github.com/michalschroeder/ci-tui/commit/3f0a63b26300b048017117962a5f7d46aa373d13))
* **quick-005:** complete show full datetime in build footer plan ([61a2b6a](https://github.com/michalschroeder/ci-tui/commit/61a2b6a6e6563d6953d79a5379e3b9624ee8d0f2))
* **quick-006:** archive r-hotkey refresh git changes plan ([076beab](https://github.com/michalschroeder/ci-tui/commit/076beab2faf3cc22f326ebc70db4a9d38d067db5))
* **quick-006:** complete r-hotkey refresh git changes plan ([0fc5529](https://github.com/michalschroeder/ci-tui/commit/0fc5529c085d1aae79388fc7b958449dfcf6ef3e))
* **quick-007:** add planning artifact ([d552c87](https://github.com/michalschroeder/ci-tui/commit/d552c8707a234e194781432621afb7c00e9ba850))
* **quick-007:** complete remove '+N more' from files section plan ([94e7219](https://github.com/michalschroeder/ci-tui/commit/94e7219c8b5e19ef27e69998f4bc42ff4f27dd82))
* **quick-008:** complete research self-hosting requirement plan ([0b22be9](https://github.com/michalschroeder/ci-tui/commit/0b22be9a5f90586d6be3f7c9bbd3618a164e116f))
* **quick-008:** remove completed self-hosting research task ([dff0b6d](https://github.com/michalschroeder/ci-tui/commit/dff0b6d196b70a82b57ca34b0a914f140de709d5))
* **quick-008:** research self-hosting requirements for CI-TUI ([05aa45e](https://github.com/michalschroeder/ci-tui/commit/05aa45e57bd581d1d20873c3a35cfd2c1119e01e))
* **quick-009:** archive quick task plan artifact ([0927092](https://github.com/michalschroeder/ci-tui/commit/09270925c1e566676fb2306db7f4edd699f0fcd0))
* **quick-009:** complete replace docker-compose exec with docker exec/run plan ([a8be408](https://github.com/michalschroeder/ci-tui/commit/a8be408dc29cd66860504a2549654afac3acfa68))
* **quick-010:** remove docker-compose from Docker image ([77556cd](https://github.com/michalschroeder/ci-tui/commit/77556cd518faa49e5d94ff1fa3e4f50763d6ef6a))
* **quick-011:** archive quick task plan artifact ([4aee532](https://github.com/michalschroeder/ci-tui/commit/4aee532cb42369dffa3aa9900bd2d5070514a876))
* **quick-011:** complete create CI-TUI config for self-hosting plan ([a359c9f](https://github.com/michalschroeder/ci-tui/commit/a359c9f5cde86b16da0dca42640c2e8c437190c1))
* **quick-012:** archive quick task plan artifact ([c251fe6](https://github.com/michalschroeder/ci-tui/commit/c251fe671bec03921ceb1103df8da866b38bc845))
* **quick-012:** complete fix check output panel scrolling plan ([38a1886](https://github.com/michalschroeder/ci-tui/commit/38a188640b32046e68b54db66184030976f570fe))
* **quick-013:** add config validation with schema error messages ([4759f48](https://github.com/michalschroeder/ci-tui/commit/4759f489263aeb0de88d28653d8761ec07bfdb1c))
* **quick-013:** complete config validation quick task ([956c546](https://github.com/michalschroeder/ci-tui/commit/956c54644919dcde184df610edef0efb991b1ab5))
* **quick-014:** add CI/CD pipeline with GitHub Actions ([a054c1a](https://github.com/michalschroeder/ci-tui/commit/a054c1a6f2b19333d40bdb0b37e20698e5af2e67))
* **quick-014:** complete CI/CD pipeline quick task ([7f6c902](https://github.com/michalschroeder/ci-tui/commit/7f6c902e6b3a8a2bce6c963e76edee750d7030da))
* **quick-015:** add CONTRIBUTING.md with release process ([7a5530d](https://github.com/michalschroeder/ci-tui/commit/7a5530d0eb359e5fe1f66728e9db8245de427c7f))
* **quick-015:** add Release Please for automated releases ([820cada](https://github.com/michalschroeder/ci-tui/commit/820cada8afeb86367b9b97e23625a5ec2598cf7d))
* **quick-015:** complete Release Please quick task ([d58b510](https://github.com/michalschroeder/ci-tui/commit/d58b510fc6d984cc1ce1a5273ca690ee7d379b90))
* **quick:** archive completed planning artifacts for tasks 001-007 ([167e2e9](https://github.com/michalschroeder/ci-tui/commit/167e2e90dca844b73610d28e3a79c357346ccf62))
* **quick:** archive quick task 008 plan artifact ([979b111](https://github.com/michalschroeder/ci-tui/commit/979b11166ef340f417fa7613d4bd4c337d31656b))
