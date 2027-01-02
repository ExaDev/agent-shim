## [19.0.4](https://github.com/ExaDev/agent-shim/compare/v19.0.3...v19.0.4) (2027-01-02)

### Bug Fixes

* **shim:** wait out a sharing violation when removing the claude shim ([ac30359](https://github.com/ExaDev/agent-shim/commit/ac30359382423fa6e4bdf2dd4a410f781029a65c))

### Tests

* **shim:** hold a file open while the shim removes it on Windows ([abad599](https://github.com/ExaDev/agent-shim/commit/abad59948cc98825c7fef2f98915aaf956b195c9))

## [19.0.3](https://github.com/ExaDev/agent-shim/compare/v19.0.2...v19.0.3) (2027-01-02)

### Bug Fixes

* **check-repo:** warn when the secrets filter names a missing file ([0d8a54f](https://github.com/ExaDev/agent-shim/commit/0d8a54fb934f319c2f7f6f51c3c9cfa9836f8b54))

## [19.0.2](https://github.com/ExaDev/agent-shim/compare/v19.0.1...v19.0.2) (2027-01-02)

### Bug Fixes

* **hook:** run only the pre-push checks a push can break ([2fecb6c](https://github.com/ExaDev/agent-shim/commit/2fecb6cf478bfb50c3039800592528a92ed631f4))

### Build System

* **deps:** bump rustix from 1.1.6 to 1.1.7 ([86770a3](https://github.com/ExaDev/agent-shim/commit/86770a31056fb846d477fbb22ae6def2d60c08da))
* **deps:** bump unicode-segmentation from 1.13.3 to 1.14.0 ([08df271](https://github.com/ExaDev/agent-shim/commit/08df27129823fbd4dd873f76e1b16b2fe517f9ee))

## [19.0.1](https://github.com/ExaDev/agent-shim/compare/v19.0.0...v19.0.1) (2027-01-02)

### Bug Fixes

* **door:** write why a model list failed before saying that it did ([45b3c1b](https://github.com/ExaDev/agent-shim/commit/45b3c1b2aaa9eff290fcbe1e160e9f163c19a1c2))
* **launcher:** refuse a launch loop on Windows ([99295c7](https://github.com/ExaDev/agent-shim/commit/99295c781ffa3cb716f8747d516bc24d5b7aeb8a))
* **paths:** write a resolved Windows path without its verbatim prefix ([5ce99ff](https://github.com/ExaDev/agent-shim/commit/5ce99ff10c4de06da1c102610da13ec86f8fee01))
* **shim:** find programs on the Windows search path ([dba7b5f](https://github.com/ExaDev/agent-shim/commit/dba7b5f14fd2d27c0eb84131a93efaef29ba7ce2)), closes [ExaDev/agent-shim#1188](https://github.com/ExaDev/agent-shim/issues/1188)

### Tests

* **door:** judge the native sampler by the stack it writes ([2ee5fe4](https://github.com/ExaDev/agent-shim/commit/2ee5fe46f406dfda2a3b0f8ca963cdd1300e0c97))
* **shim:** expect the separator the platform joins a path with ([a3324e1](https://github.com/ExaDev/agent-shim/commit/a3324e16cc69f7cb8c242932bad84d139677a968))
* **xtask:** run git in the throwaway repositories without the host's configuration ([74b35ce](https://github.com/ExaDev/agent-shim/commit/74b35ce9f1523de81d2fc08b04b1d1a7305269f9))

## [19.0.0](https://github.com/ExaDev/agent-shim/compare/v18.3.3...v19.0.0) (2027-01-01)

### ⚠ BREAKING CHANGES

* agent-shim/wasm is no longer published.
* move the Rust workspace to the repository root and set version 19.0.0
* remove the remaining TypeScript sources, part 1
* remove the remaining TypeScript sources, part 2
* remove the remaining TypeScript sources, part 3
* remove the remaining TypeScript sources, part 4
* remove the TypeScript conformance runner's tests
* remove the TypeScript front door, part 1
* remove the TypeScript front door, part 2
* remove the TypeScript front door, part 3
* remove the TypeScript launcher, resolver and agent reader
* remove the TypeScript statusline, part 1
* remove the TypeScript statusline, part 2
* remove TypeScript providers, configuration and command helpers
* remove TypeScript supervision, headroom, MCP and update
* remove TypeScript usage, models and selection
* the package no longer has a library surface for JavaScript.

### Features

* **claude-print:** add agent-shim-claude-print stream-json client ([1f98994](https://github.com/ExaDev/agent-shim/commit/1f9899445dab48c89afe31e45c26aea45e0403af))
* **cli:** answer the status and settings commands of the daemons natively ([d37e635](https://github.com/ExaDev/agent-shim/commit/d37e635e9a26f41b033a554e2d65f19050b34c48))
* **cli:** extend command parser with option values and port core config CLI commands ([19d546b](https://github.com/ExaDev/agent-shim/commit/19d546ba37dabb9ba4a9b6c4fef35b12982b84ae))
* **cli:** launch Codex natively behind AGENT_SHIM_NATIVE ([f12eb0a](https://github.com/ExaDev/agent-shim/commit/f12eb0a4185c2e52e1b9d556bdc7b05e87633c62))
* **cli:** launch the client natively behind AGENT_SHIM_NATIVE ([1fdb4a7](https://github.com/ExaDev/agent-shim/commit/1fdb4a7eb1be635d41cde69a2a5bbeb9165724ab))
* **cli:** port check, doctor and configure CLI commands ([385f5be](https://github.com/ExaDev/agent-shim/commit/385f5beef0b243108ef2b750d964a41795439b0d))
* **cli:** port Claude and Codex launch orchestration and farm disk I/O ([351acc8](https://github.com/ExaDev/agent-shim/commit/351acc869750541d9760d1440eb25611ceaad487))
* **cli:** port completion, shim, session, usage and account CLI commands ([d68f04e](https://github.com/ExaDev/agent-shim/commit/d68f04e4f2c42891bf7f21b55aa828b47c43fb5c))
* **cli:** port headroom supervisor, allowlist verification and routing commands ([e1b00f0](https://github.com/ExaDev/agent-shim/commit/e1b00f0232708b9f02c5afb18a0683ca49a8d21d))
* **cli:** port interactive TTY pool supervision, control plugin and compaction ([0dffed2](https://github.com/ExaDev/agent-shim/commit/0dffed2c546108a4af02cd1849f5d44fabf731a8))
* **cli:** port provider, model, job and credential CLI commands ([e896a3f](https://github.com/ExaDev/agent-shim/commit/e896a3f7efcb134254309deb8559d189ebea2d66))
* **cli:** port stdio JSON-RPC MCP server and self-update subsystem ([253c973](https://github.com/ExaDev/agent-shim/commit/253c9734c0d61f9e41846027f9319f63c664cb41))
* **cli:** run the MCP server, front door and hidden commands natively ([a6d927f](https://github.com/ExaDev/agent-shim/commit/a6d927fce7ec044f1823fc4dea82538194287b29))
* **cli:** run the ported commands in the binary when AGENT_SHIM_NATIVE is 1 ([b9757c7](https://github.com/ExaDev/agent-shim/commit/b9757c7fc509058f3a4c7b44e9fc32aa28ee34f7))
* **cli:** sign in and out of ChatGPT natively behind AGENT_SHIM_NATIVE ([4a99005](https://github.com/ExaDev/agent-shim/commit/4a9900506d9a1f21d7ac11a6c58810f5eb1cf719))
* **core:** port agent tree reader, check/doctor reports, shim and version discovery ([f5aea9e](https://github.com/ExaDev/agent-shim/commit/f5aea9ee27954f2e6579cd3e9ed10adedc45f6f5))
* **core:** port config file store and CRUD stores ([d674642](https://github.com/ExaDev/agent-shim/commit/d674642794ac475b6797189c3519d6b99c2dcd85))
* **core:** port credential resolution, cache and login lending grants ([6938935](https://github.com/ExaDev/agent-shim/commit/69389356f4971ddba4b649e3bc5553fc39ea189b))
* **core:** port launcher core, farm planner and Codex/Antigravity translators ([260749b](https://github.com/ExaDev/agent-shim/commit/260749ba9d0f15a7c240ab503652db2d5f4f2f94))
* **core:** port transactional identity rename state machine and journal ([ca09bd5](https://github.com/ExaDev/agent-shim/commit/ca09bd5f28e15c7cbbe53d321228fe973d75d84e))
* **core:** port usage scanning, rate-limit classification and pool ranking ([cd36573](https://github.com/ExaDev/agent-shim/commit/cd36573333de257507adb9027407cd3b503a0615))
* **dev:** add tools/agent-shim-dev porting labs, verifiers and capture decoders ([e169f05](https://github.com/ExaDev/agent-shim/commit/e169f0501aa6711e88c41a07c4e8105042ef8e53))
* **door:** add HTTP, Codex, Antigravity provider mounts, lending and background keepers ([70562c0](https://github.com/ExaDev/agent-shim/commit/70562c0949b6d0a1c5a65158b14bd9b9f15fbf7e))
* **door:** add Remote Control tracker, credential store, stream hub, questions, writes and session commands ([38883c4](https://github.com/ExaDev/agent-shim/commit/38883c4edc06d70459d26e058a2da0b94c6b55d4))
* **door:** add request pipeline, byte-span splicers, headroom hop and usage middleware ([e104b94](https://github.com/ExaDev/agent-shim/commit/e104b9413289a414f65aa88035429319dda15624))
* **door:** add self-hosted CCR v2 surface, SSRF-hardened web_fetch and upstream RC mirroring ([b59b62a](https://github.com/ExaDev/agent-shim/commit/b59b62a3c717584be25f9d3539c7626dffc0c6e7))
* **door:** add supervisor, listeners, LiveSessionRegistry, custody and SIGUSR2 handover ([499b859](https://github.com/ExaDev/agent-shim/commit/499b859987a7372c92da5986ed52a15a3311b6d8))
* **door:** add unified oRPC/REST/OpenAPI control plane, event hub and RC web client ([d6661ec](https://github.com/ExaDev/agent-shim/commit/d6661ec092d50506c3892cd69159d0c1e4ad4622))
* **door:** wire full front door daemon, capture, listener readings and real client port ([8fdfdf6](https://github.com/ExaDev/agent-shim/commit/8fdfdf68108a7c752a7543400c6c748e49d95647))
* **host:** add cross-platform RealPorts and raw-TTY prompt engine ([de8e4c6](https://github.com/ExaDev/agent-shim/commit/de8e4c6e177b2a9ddb7574d0712befc64ac7748e))
* **host:** add jiff IANA DST anchors, Keychain backend and directory watcher ([7291ac3](https://github.com/ExaDev/agent-shim/commit/7291ac3d22ffebcdc95664b0be281e863ca4e51d))
* **net:** add agent-shim-net with ring X.509 CA/leaf minting and legacy RSA support ([715330d](https://github.com/ExaDev/agent-shim/commit/715330d4dd407a96c9f4523e38c89c0f19222798))
* **net:** add CONNECT parser, multi-mode TLS MITM/ALPN tap/SNI and HTTP/UDS clients ([cf8f8ac](https://github.com/ExaDev/agent-shim/commit/cf8f8ac5a6b97c732f9d454ba8bd4a278ec2e1d6))
* **net:** add RFC 1035 DNS bypass resolver and rotating source-port dialer ([a8f3cc2](https://github.com/ExaDev/agent-shim/commit/a8f3cc26993f10256c34346851ca9caeac457061))
* **os:** add Unix process, signal, TTY, fs and SCM_RIGHTS IPC wrappers ([fb3d530](https://github.com/ExaDev/agent-shim/commit/fb3d530d421e52e25386536b553c1bb2172495f6))
* **win:** add agent-shim-win Win32 FFI boundary crate ([e74ab73](https://github.com/ExaDev/agent-shim/commit/e74ab73bf435189ccbf6e52990ede2a975997657))
* **xtask:** add dist-npm, release, hooks, check-repo and width-tables subcommands ([635ad37](https://github.com/ExaDev/agent-shim/commit/635ad371851e6de5b886649a34467e12e0b7ea09))

### Bug Fixes

* **capture:** write each record's time first ([5151c2c](https://github.com/ExaDev/agent-shim/commit/5151c2c5d7eb3c9ed84fe9859c3c3dee0a4f5769))
* **catalogue:** name only the fault of a Codex login that cannot be read ([b5f3a63](https://github.com/ExaDev/agent-shim/commit/b5f3a636fd49c32ee0d8165be334a8a6d4c6ab4d))
* **catalogue:** read a model list that opens with a byte order mark ([eab1b36](https://github.com/ExaDev/agent-shim/commit/eab1b3643e1e75d347a231cd84a80936cec1c7a6))
* **catalogue:** read base URLs, model patterns and ids as the configuration does ([05dee21](https://github.com/ExaDev/agent-shim/commit/05dee21f465e58700a6c7a2acb63d8d20aa17ab6))
* **check:** validate every configuration file above the directory it is asked about ([82ac4c3](https://github.com/ExaDev/agent-shim/commit/82ac4c33de3bcabceb9cb428dd0252716f9b3afd))
* **ci:** smoke test doctor with and without a Claude Code to find ([b7f288f](https://github.com/ExaDev/agent-shim/commit/b7f288fca18eb865d181e8637afe7cd4a05bfe1c))
* **claude-print:** probe usage with the arguments and errors the SDK gives ([9e93a71](https://github.com/ExaDev/agent-shim/commit/9e93a71aa2b1adb659c924ab44b8a7111851b8a3))
* **claude-print:** retry transient ETXTBSY when spawning claude subprocess ([16a9179](https://github.com/ExaDev/agent-shim/commit/16a91793f45168da0500cb24ac17cc23f2a64326))
* **cli:** answer the identity commands as the TypeScript does ([91483c7](https://github.com/ExaDev/agent-shim/commit/91483c7667f4c585228879097b749ab12bdf5d2d))
* **cli:** answer the job commands as the TypeScript does ([1d2c082](https://github.com/ExaDev/agent-shim/commit/1d2c082719a6a317c78b3f6dc14c1e8d27733afb))
* **cli:** answer the profile, rule and pool commands as the TypeScript does ([fce895b](https://github.com/ExaDev/agent-shim/commit/fce895b0b13187843ee256ebaf031f922285b00f))
* **cli:** answer the provider and credential commands as the TypeScript does ([b0bd807](https://github.com/ExaDev/agent-shim/commit/b0bd8076b648ed059db937f2a4ae0a38bf3e458c))
* **cli:** answer the route and model commands as the TypeScript does ([2f7cf7a](https://github.com/ExaDev/agent-shim/commit/2f7cf7a8164936b0384c0cc98ad4d399c6eec60c))
* **cli:** complete the launcher flags after every command named run ([192ad8a](https://github.com/ExaDev/agent-shim/commit/192ad8a14358ed2cf4d800f202f74d10c2b9f7f8))
* **cli:** exit as a failure when a store turns a change down ([e4fb16c](https://github.com/ExaDev/agent-shim/commit/e4fb16c72481735aadb46a60be188988b78de0ac))
* **cli:** fail a provider rename whose usage or catalogue state cannot be moved ([6ef9d67](https://github.com/ExaDev/agent-shim/commit/6ef9d67f9f2f5e867811e614aefa15ece6f5024b))
* **cli:** keep the order of the provider aliases when rewriting them ([963bdb6](https://github.com/ExaDev/agent-shim/commit/963bdb654656ccc0f92cb0c7faef0bccb9ff1cf7))
* **cli:** leave the usage snapshot directory as it is when renaming a provider ([26b5957](https://github.com/ExaDev/agent-shim/commit/26b59570d7bfb7143758a42f1edcae3f3e3e0564))
* **cli:** move a renamed provider credential in the Keychain cache format ([eb6ffc2](https://github.com/ExaDev/agent-shim/commit/eb6ffc22dc404ce03af22b7ed56778a5396f2b36))
* **cli:** refuse a bad pool compaction share as commander does ([1d0e615](https://github.com/ExaDev/agent-shim/commit/1d0e6156522517fea104224300e93de1ab60edc6))
* **cli:** refuse a bad profile set value as commander does ([4a70959](https://github.com/ExaDev/agent-shim/commit/4a7095942ed00982d6a901cb3a597d2e33775dc0))
* **cli:** refuse a wrong command line as the TypeScript does ([095f285](https://github.com/ExaDev/agent-shim/commit/095f2858da4e450c5041aee8d73ff4bd15f9ba3d))
* **cli:** report a broken provider aliases file after adding or changing a provider ([dd48698](https://github.com/ExaDev/agent-shim/commit/dd48698c6d264c47417051996856164390713c79))
* **cli:** report an invalid option value as commander does ([df08564](https://github.com/ExaDev/agent-shim/commit/df08564290398f7c051c68c91feefe79a3cd6c02))
* **cli:** report an unreadable active identity in Node's words ([a0a5a1b](https://github.com/ExaDev/agent-shim/commit/a0a5a1b5e7bebc2a8eeb6f1cc67cd694b8fed468))
* **cli:** report an unreadable Codex login in Node's words wherever it is read ([73957a3](https://github.com/ExaDev/agent-shim/commit/73957a38b700fc85488ccc3466d97fdf2fbb76be))
* **cli:** report malformed JSON in the words `JSON.parse` uses ([3f6aacc](https://github.com/ExaDev/agent-shim/commit/3f6aaccc889f95aad1794af6e16dad6aee2160bd))
* **cli:** run the binary's own commands when it is started as claude ([a11665c](https://github.com/ExaDev/agent-shim/commit/a11665c406a215ac9277b0e6431ce9f7a052222c))
* **cli:** stop offering stack traces from AGENT_SHIM_DEBUG ([cd69f57](https://github.com/ExaDev/agent-shim/commit/cd69f57760c77a8090579a1f04ca53ea01c573df))
* **cli:** word a failed client spawn and write lock files as Node does ([370668e](https://github.com/ExaDev/agent-shim/commit/370668ebef1269c2c5c030918e247eeea86349f2))
* **codex:** bound a whole app-server read and refuse malformed windows ([eef0036](https://github.com/ExaDev/agent-shim/commit/eef00365973e85e41d33649ce4e8b62227e301f6))
* **config:** keep an empty pools object when the last pool is removed ([e3e6dce](https://github.com/ExaDev/agent-shim/commit/e3e6dce7830541b75c544472487481c45791898d))
* **config:** refuse a blank store file instead of reading it as absent ([398bef5](https://github.com/ExaDev/agent-shim/commit/398bef5bb0a4d865d310b3a4ca1824e2f80d16f5))
* **config:** resolve a relative directory rule against the working directory ([18af870](https://github.com/ExaDev/agent-shim/commit/18af870b1d87935bf25a23b9c6deddd0c97bd9a2))
* **config:** warn about settings a newer release wrote and say why a provider file was skipped ([3af084b](https://github.com/ExaDev/agent-shim/commit/3af084b4c9dffd3a6e63d2d98cf4d6c6411ef87f))
* **config:** write numbers and switches as agent-shim 18 writes them ([3b7f3a1](https://github.com/ExaDev/agent-shim/commit/3b7f3a1ed457d35c262210a296a0b0b43472d882))
* **core:** refuse an unsafe identity selector as TypeScript does ([192a079](https://github.com/ExaDev/agent-shim/commit/192a079358588a7dbfbb0b4c09929400a55a29bd))
* **core:** tell a read that failed for the moment from a faulty file ([d0a17d5](https://github.com/ExaDev/agent-shim/commit/d0a17d5c1d17638997277307c2e8d6d882d03a95))
* **doctor:** list former provider names in recorded order ([46a7f5b](https://github.com/ExaDev/agent-shim/commit/46a7f5b4fac6d03a9d25039ec0dbf89f9199e4c6))
* **doctor:** write the keys of a Codex identity finding in the order the TypeScript does ([25340e5](https://github.com/ExaDev/agent-shim/commit/25340e595b582a0197b521b37d0ff1b81bb020c7))
* **door:** answer from the command line's own code instead of stubs and partial copies ([4f4c769](https://github.com/ExaDev/agent-shim/commit/4f4c7695a90c249649b429fa7ca5c16c483dfe2e))
* **door:** ask every lender at once and forget a connector no longer lent ([1d56e30](https://github.com/ExaDev/agent-shim/commit/1d56e3079f9e499cf5f560013eae8022e5503347))
* **door:** bind the handover socket outside the state root ([becab8e](https://github.com/ExaDev/agent-shim/commit/becab8e2924231da4e80aff69f6a6c348555a048))
* **door:** bound the check and doctor reports and own their failures ([31490fd](https://github.com/ExaDev/agent-shim/commit/31490fd9f763dfd34817d47ad6220921087b47d2))
* **door:** cap a page of session events when no limit is given ([244e860](https://github.com/ExaDev/agent-shim/commit/244e860f030cb460ee816361ada8ac0f9dc7d969))
* **door:** choose between two registry entries of a session the same way every time ([f0146df](https://github.com/ExaDev/agent-shim/commit/f0146df5cf0e8bf3ddddbde8c612dd3ce98ddadd))
* **door:** compile for Windows ([5766b32](https://github.com/ExaDev/agent-shim/commit/5766b32284d4686e374da7ca7a0b1587df2e048f))
* **door:** compile the headroom hop's tests on Unix only ([cb11cf5](https://github.com/ExaDev/agent-shim/commit/cb11cf528efab467ee35172eb089dbf2d73960ae))
* **door:** confirm a goal, compaction or turn before reporting it ([48752d3](https://github.com/ExaDev/agent-shim/commit/48752d3ae20e747bdccb4f45d3c88d81e015badc))
* **door:** connect account moves, model families and passthrough capture ([3b87087](https://github.com/ExaDev/agent-shim/commit/3b870878f874dcbee01b011edfbf64b62cc7d182))
* **door:** connect the pieces the door was assembled without ([58b8941](https://github.com/ExaDev/agent-shim/commit/58b8941bb1f23e6d28a40c38c2e38b5c856ab119))
* **door:** cut Remote Control excerpts and read rate limits as the TypeScript does ([3d72af4](https://github.com/ExaDev/agent-shim/commit/3d72af4a160e2d877e4d2062e650bedcf3b2cb13))
* **door:** declare the message, close and error frames of each event stream ([aeae380](https://github.com/ExaDev/agent-shim/commit/aeae380aac7b34d047da81e4d1f1bfdaf18b5778))
* **door:** describe the typed API as the TypeScript door does ([945015b](https://github.com/ExaDev/agent-shim/commit/945015b53be3bf815c7a8674a3b423b412cb91a0))
* **door:** finish a shared piece of work whoever stops waiting for it ([1600183](https://github.com/ExaDev/agent-shim/commit/16001834fbbb8f5e15c605f4d84e0702bbe766ff))
* **door:** follow a remote session by what its worker said ([3fa2ade](https://github.com/ExaDev/agent-shim/commit/3fa2ade7a29dd95701b7dd993c7957d1de9d79f7))
* **door:** give each daemon a session of its own ([b0d05af](https://github.com/ExaDev/agent-shim/commit/b0d05afaff25c5e92ee020cb505233f510fd0aab))
* **door:** give up a handover as soon as its successor ends ([37a038c](https://github.com/ExaDev/agent-shim/commit/37a038c5f049b6d428c1ec79c6b67d1161309e80))
* **door:** guard identity add and remove through the API as the commands do ([d1b05ce](https://github.com/ExaDev/agent-shim/commit/d1b05cee750645aac9a5f963a4833b77a6410f8d))
* **door:** import the detached spawn where a restart without Unix needs it ([d5fd681](https://github.com/ExaDev/agent-shim/commit/d5fd68164ad660f18fc44c5a82cb339cc34dfa00))
* **door:** import what only the signal handler uses on Unix alone ([912e1c3](https://github.com/ExaDev/agent-shim/commit/912e1c36103c4cf7a26896d6c2141f0182cf0090))
* **door:** keep a removed identity's id taken until its credential is gone ([30abfd1](https://github.com/ExaDev/agent-shim/commit/30abfd12682b3a0d1fc6b2e37baacf948a438c25))
* **door:** keep the daemon's process lifecycle and Codex login as the TypeScript does ([d3fb901](https://github.com/ExaDev/agent-shim/commit/d3fb9019d75cb28c74d6d94ad9679cc9b597aec7))
* **door:** leave scheduled work to the successor while draining ([14ebef9](https://github.com/ExaDev/agent-shim/commit/14ebef99935448139a39a1276b4ec73a492c2beb))
* **door:** leave the addresses to the old door when a successor cannot adopt them ([20408cc](https://github.com/ExaDev/agent-shim/commit/20408ccebe127c7cbe45ffb0d4267196e40cb2c3))
* **door:** let a local Antigravity agent go once it has answered ([ccf23fb](https://github.com/ExaDev/agent-shim/commit/ccf23fbf67dd6f0285618429b1cc14cd5199e09a))
* **door:** let the first max_tokens number decide ([2639aa9](https://github.com/ExaDev/agent-shim/commit/2639aa9c84b8477b2445d917c53c3d559629d57a))
* **door:** log where a stalled door was held and sample its stack on macOS ([3898399](https://github.com/ExaDev/agent-shim/commit/3898399dfc645d7f50695cbcf6b09945a451c21d))
* **door:** look for a stored list's settings digest where it is written ([14e2be6](https://github.com/ExaDev/agent-shim/commit/14e2be66ca361bb5cf9155c606fecb0d0edf2dda))
* **door:** name a sampler that cannot be started in the words Node uses ([7c7e640](https://github.com/ExaDev/agent-shim/commit/7c7e6409355590fa57c52e0258d5808dfe68b005))
* **door:** name the request whose usage record could not be stored ([5efe1a1](https://github.com/ExaDev/agent-shim/commit/5efe1a1443865edce6df83bf17c0f31eb12dba74))
* **door:** never read a directory that cannot be listed as an empty one ([01cbcc6](https://github.com/ExaDev/agent-shim/commit/01cbcc6a9c7b15dc6021e18c3fc773240458151a))
* **door:** never take an unreadable record for a launch that ended ([c5381c3](https://github.com/ExaDev/agent-shim/commit/c5381c3dd39f73b4c0dae969f4ded418cdd55f53))
* **door:** place a session's requests where its main loop's context says ([3ae093d](https://github.com/ExaDev/agent-shim/commit/3ae093d2ca094db9bd361ec4871526603dda15ac))
* **door:** rank a target by its own history ([ea45174](https://github.com/ExaDev/agent-shim/commit/ea45174b5e732e92004c8e40763237120532a456))
* **door:** read a process that exited unreaped as not running off Linux ([dd206c5](https://github.com/ExaDev/agent-shim/commit/dd206c57e2adba64d16ceb01e5f1b8a5cfec44b8))
* **door:** refresh and read a provider's model list with the logins requests use ([8b12519](https://github.com/ExaDev/agent-shim/commit/8b12519ea9f0c9aac65a85d8562ddca3c14a3712))
* **door:** refuse a borrowed call when who lends for it cannot be read ([a1a872c](https://github.com/ExaDev/agent-shim/commit/a1a872c08efc2730d124bfa401c87f2969d78921))
* **door:** refuse a route override the door cannot route ([9ab67df](https://github.com/ExaDev/agent-shim/commit/9ab67dfda5e0c7ad8592e82114cd90d3f615b49e))
* **door:** refuse a web search that runs past its declared length ([c29dcd2](https://github.com/ExaDev/agent-shim/commit/c29dcd29e94ca9bdcd6f5e90117cbc824b46c44e))
* **door:** refuse invalid input in the words the typed API uses ([ba55b62](https://github.com/ExaDev/agent-shim/commit/ba55b6202d9da5eebba49495c0c8a2d64e7a6a26))
* **door:** refuse invalid input with the typed API's structured issues ([1d08649](https://github.com/ExaDev/agent-shim/commit/1d0864905b1abad37769fb76f5404e8778dc5c93))
* **door:** refuse to serve where no launch can find the door ([8e5d324](https://github.com/ExaDev/agent-shim/commit/8e5d3240723123da2ec890b721c61fcf3a086aa2))
* **door:** refuse, log and keep directory modes as a running TypeScript door does ([93f0294](https://github.com/ExaDev/agent-shim/commit/93f02946ded21c0806a53d8c71254d1dce6653c7))
* **door:** resolve every session's route in one pass for rc.status ([52667ce](https://github.com/ExaDev/agent-shim/commit/52667ce466dce327f4a95ca39513b9acc55823b4))
* **door:** route by the person's configuration and say when it cannot be read ([fd6ca55](https://github.com/ExaDev/agent-shim/commit/fd6ca55e22fc122d8733f91d718dcb0889f9253b))
* **door:** run scheduled jobs and window openings as the identity they name ([f363a05](https://github.com/ExaDev/agent-shim/commit/f363a0553d7474c889815eab7d0393184bdb460d))
* **door:** say when sessions or Codex providers cannot be listed ([e666561](https://github.com/ExaDev/agent-shim/commit/e6665616328f7f3b83308effb2a71d1e20885be5))
* **door:** say why a headroom supervisor was not started ([c060cd3](https://github.com/ExaDev/agent-shim/commit/c060cd3587d1ad636d96cd02fd5e579140cc4500))
* **door:** serve a handover's successor under the token of the door it replaces ([5c7b872](https://github.com/ExaDev/agent-shim/commit/5c7b8724b3f371083fe2cf9214e4fe5170835572))
* **door:** serve the transparent surface AGENT_SHIM_TRANSPARENT_SURFACE names ([660b213](https://github.com/ExaDev/agent-shim/commit/660b213aa3bf114761a5b0c16568d1b4c07b78c2))
* **door:** show a response its route did not end as cut short ([9e4dd7a](https://github.com/ExaDev/agent-shim/commit/9e4dd7af5dd0a882e2399bb2c24dfe7af5737533))
* **door:** speak the typed API as the oRPC client reads it ([6cfc609](https://github.com/ExaDev/agent-shim/commit/6cfc6098e0f985f63a0b59f4b7262f4c411f9752))
* **door:** wire credentials, pools and session events as the configuration says ([438f820](https://github.com/ExaDev/agent-shim/commit/438f82024bc898b1412b2e99e27885a4bc33deab))
* **headroom:** keep a daemon whose sessions cannot be listed ([8033fd8](https://github.com/ExaDev/agent-shim/commit/8033fd879b748f44bd45c101f18ccf42080ddedc))
* **headroom:** read and write the routing setting and the MCP permissions as the TypeScript does ([90da6e0](https://github.com/ExaDev/agent-shim/commit/90da6e092bcae0ec877c6dec1a45e40b29982411))
* **headroom:** serve the socket from a short directory under a long state root ([6e11c43](https://github.com/ExaDev/agent-shim/commit/6e11c43bbe61cfd73ed9b1d64dde09b7b5bbc488))
* **identities:** look again when the identities directory is another one ([aeee719](https://github.com/ExaDev/agent-shim/commit/aeee7194c945df9fbc87f7aa4e1b32149f355ce3))
* **identity:** hold the names lock for every change that names one ([f33fb17](https://github.com/ExaDev/agent-shim/commit/f33fb17786ca1e745cb52c68d1c70792fc95eb2a))
* **identity:** keep an interrupted rename while what tells it finished cannot be read ([de4c05b](https://github.com/ExaDev/agent-shim/commit/de4c05b28172ce04b44221f6fedd9d7adbdf8cf3))
* **identity:** pass on a fault of the moment when reading the identities ([6ca8d40](https://github.com/ExaDev/agent-shim/commit/6ca8d40b56edbac137ef666310f89fc7a820fbef))
* **identity:** refuse a removal or move while a launch record cannot be read ([4a8c6d3](https://github.com/ExaDev/agent-shim/commit/4a8c6d3200437be37e6af86cf354df528fb9275e))
* **identity:** refuse where a safety check could not be made ([c59bc99](https://github.com/ExaDev/agent-shim/commit/c59bc990b8fedb09cb2028642f76293f9aecc04b))
* **launcher:** report a file operation the system refuses ([df8829b](https://github.com/ExaDev/agent-shim/commit/df8829b0692ae0c2de047f98006e1d3bad5d390b))
* **lending:** read a lender's login from its Keychain item before its file ([d6c26a8](https://github.com/ExaDev/agent-shim/commit/d6c26a845545cb67dc17e679eda9bfa33c1c9d50))
* **lending:** read a lender's login off the door's event loop ([5da8e03](https://github.com/ExaDev/agent-shim/commit/5da8e03eb7afd3c225247c61e9a6db723c47ef88))
* **lint:** make the repository's lint command accept the parity stand-in client ([2ac0677](https://github.com/ExaDev/agent-shim/commit/2ac0677de39ea02b526a2cf01d9286186901d0f5))
* **log:** cut a quoted text by its UTF-16 length ([36ce340](https://github.com/ExaDev/agent-shim/commit/36ce3409446b282a2f054d3afabcfce4682dd22f))
* **mcp:** answer lines that arrive together in the order the SDK does ([b4f0f07](https://github.com/ExaDev/agent-shim/commit/b4f0f07d2dc7f65cf54c0c2d8f929b80c871d315))
* **mcp:** drop the replies still waiting on the door when the input ends ([7c82eb6](https://github.com/ExaDev/agent-shim/commit/7c82eb6193f8274daa0f8c829584a190c0d0e622))
* **model:** pass on a read of the offered models that failed for the moment ([d43851c](https://github.com/ExaDev/agent-shim/commit/d43851cf24b4c186eb4d6cdd4fc2af54abb1895e))
* **models:** say when a provider a selector names cannot be read for the moment ([34875a6](https://github.com/ExaDev/agent-shim/commit/34875a6911fa05b6f27898f729d20f0195408adc))
* **net:** answer a refused upgrade as the host answered it ([8ad79c0](https://github.com/ExaDev/agent-shim/commit/8ad79c051a360600ca99011c3fc57fc7406dbefc))
* **net:** end a session with what it was decided on, and not before ([3082c14](https://github.com/ExaDev/agent-shim/commit/3082c14d72b0d9a29efb25fc88bc17cf31b07c17))
* **net:** keep a listener open when an accept fails ([201f7f6](https://github.com/ExaDev/agent-shim/commit/201f7f637db49b269b1dadfc3059740d68752cd8))
* **net:** let a listener drain whatever its connections are doing ([406b435](https://github.com/ExaDev/agent-shim/commit/406b4352fde6c38faeb63bce1528c24e0f41af0a))
* **net:** refuse a ChatGPT sign-in as the TypeScript does ([2d25d7c](https://github.com/ExaDev/agent-shim/commit/2d25d7cc279d23cbe16dffc344034573277a8127))
* **net:** report a name without an address as Node does ([0160dfe](https://github.com/ExaDev/agent-shim/commit/0160dfe0f5c388786078dfb40a441d664db199af))
* **os:** compile the socket, mode and Keychain code on macOS ([187ef6f](https://github.com/ExaDev/agent-shim/commit/187ef6fc74858354467235ecad68c5f388c9d6b1))
* **os:** create private directories owner-only without re-permissioning existing ones ([da7e757](https://github.com/ExaDev/agent-shim/commit/da7e757d1cebfb829a4149a6be0a90675dc7c2a2))
* **os:** leave the interval after a process-table read ends ([4d92808](https://github.com/ExaDev/agent-shim/commit/4d92808f694e68f8b82190a7ceec9d60e8e1c09d))
* **os:** start no process-table read within a minimum interval of the last ([5b820e6](https://github.com/ExaDev/agent-shim/commit/5b820e64f2482fc587ad1de8863edf7dd0487e3b)), references [#1138](https://github.com/ExaDev/agent-shim/issues/1138)
* **rc:** wait for a compaction boundary that names both counts ([5e3120c](https://github.com/ExaDev/agent-shim/commit/5e3120ce8910b43bf3d8d8af90f750bc899aa9f3))
* **rename:** find the sessions on an identity in the process table before a move ([0481a1e](https://github.com/ExaDev/agent-shim/commit/0481a1e63978163c45d06058de464a166ff512e1))
* **rename:** rewrite files and word refusals as the TypeScript does ([69659d5](https://github.com/ExaDev/agent-shim/commit/69659d5b7904c63150b1f724c494692491cbb96b))
* **resolve:** decide every matches condition natively ([c96bf36](https://github.com/ExaDev/agent-shim/commit/c96bf3606f6f1227723170067ed41128fd42d273))
* **routes:** name the keys that clash by case and the overrides file's own fault ([0428f75](https://github.com/ExaDev/agent-shim/commit/0428f75dc1378c80817638a94c235a12564941bc))
* **rust:** compile Unix-only code and imports only on Unix ([f7be97d](https://github.com/ExaDev/agent-shim/commit/f7be97dccaf2c1ef86ea2e542f713f142a79c22b))
* **rust:** end a credential command that outlives its deadline ([6a48349](https://github.com/ExaDev/agent-shim/commit/6a4834912ed71612417e974dd14bf6d0cca38b08))
* **rust:** keep the keys of a JSON object in the order they were written ([10e80fc](https://github.com/ExaDev/agent-shim/commit/10e80fc4178c0146231654e5627a7ee06f58fc5e))
* **rust:** keep the rename error under the large-error threshold on Windows ([be17f39](https://github.com/ExaDev/agent-shim/commit/be17f395568f5d57156e71ab84540c291b35d9fb))
* **rust:** name a program that cannot be started in the words Node uses ([b3d27eb](https://github.com/ExaDev/agent-shim/commit/b3d27ebb5bf61d855e56c18a628d07d59335b91b))
* **session:** print an agent's label and attributes as the TypeScript does ([bbaaefa](https://github.com/ExaDev/agent-shim/commit/bbaaefa7e64e9674d89e6f6f29bb7a4d83520f4b))
* **statusline:** answer every statusline case natively ([fdb6ce4](https://github.com/ExaDev/agent-shim/commit/fdb6ce4d19506b79ff673cfadd78b3307b84a378))
* **store:** report what cannot be read where it was taken as absent ([d0ae8f4](https://github.com/ExaDev/agent-shim/commit/d0ae8f43e6d32f3ad9fcebff08db5e7eadf06726))
* **supervise:** read a transcript in bounded chunks and lock it per path ([ba2adc9](https://github.com/ExaDev/agent-shim/commit/ba2adc97282633ac01c80c21a379ea4c54ebfc01))
* **supervise:** tell an identity that cannot be read from one that is gone ([1edc603](https://github.com/ExaDev/agent-shim/commit/1edc60388393e4e428452caa8d2d30eef17042a0))
* **update:** read the pid in the update lock as `Number` does ([ef28f8c](https://github.com/ExaDev/agent-shim/commit/ef28f8c4ac9bdc70c7987e3e30a36f54cb8765bb))
* **usage:** ask about a pool's stale members together ([ccb20da](https://github.com/ExaDev/agent-shim/commit/ccb20da9d3fa4d28a4bb2267196752e8d0818d08))
* **usage:** fail a Cloud Code quota read that cannot reach every endpoint ([07c12c7](https://github.com/ExaDev/agent-shim/commit/07c12c7dea07117c97757eae21129bd9b09c9e51))
* **usage:** give one quota read one time limit and keep its hold after an unrecorded answer ([c3f848f](https://github.com/ExaDev/agent-shim/commit/c3f848f859d6318b8f3f37d67876abf3bfc8e07e))
* **usage:** refuse a bad --since value as commander does ([9b0110c](https://github.com/ExaDev/agent-shim/commit/9b0110cf6282866b77b6806911516d57c506c82a))

### Code Refactoring

* **core:** take the URL parser from the host where a base URL is shown ([b0d542f](https://github.com/ExaDev/agent-shim/commit/b0d542f7b4fb85da1fc4ab4f5fbe141780de9a2c))
* **door:** box the data an API error rarely carries ([6e34e71](https://github.com/ExaDev/agent-shim/commit/6e34e71ab23a9147b681b734f371246d408d70f8))
* drop what only the TypeScript needed and the comments pointing at it ([99668e9](https://github.com/ExaDev/agent-shim/commit/99668e98c69a903ec3701b383443a969c5d1f9ec))
* keep what the Rust reads out of the TypeScript sources ([ddf14ea](https://github.com/ExaDev/agent-shim/commit/ddf14eaa19871d2ee5f69774b6bd491f32f5ba21))
* move the Rust workspace to the repository root and set version 19.0.0 ([c07c3c1](https://github.com/ExaDev/agent-shim/commit/c07c3c19b992e7d0456339b83199d45041181c50))
* **os:** remove the unused second lookup of a connection's process ([ba716d0](https://github.com/ExaDev/agent-shim/commit/ba716d0c6885eca914f014214c6833a91631af82))
* remove the legacy TypeScript delegate and the wasm binding ([1601cdf](https://github.com/ExaDev/agent-shim/commit/1601cdff347d82d2dc4a8a541281284ce20ce210))
* remove the Node configuration, scripts and runners ([bd1a44b](https://github.com/ExaDev/agent-shim/commit/bd1a44be64d375824a4471887d7c6fc50cbbe316))
* remove the remaining TypeScript sources, part 1 ([d68ec5a](https://github.com/ExaDev/agent-shim/commit/d68ec5a6a25ad55d354dad304925e1fb9242b5be))
* remove the remaining TypeScript sources, part 2 ([15053ba](https://github.com/ExaDev/agent-shim/commit/15053ba73a20d4197164cdc4afcea76c120cc60d))
* remove the remaining TypeScript sources, part 3 ([41f8016](https://github.com/ExaDev/agent-shim/commit/41f8016a2741a3b418e927b9e8ad0bf4d161f774))
* remove the remaining TypeScript sources, part 4 ([d592cde](https://github.com/ExaDev/agent-shim/commit/d592cde7aac5c18e671cfbb434f64c789d775beb))
* remove the TypeScript conformance runner's tests ([2626a4e](https://github.com/ExaDev/agent-shim/commit/2626a4e50a77902377e7b9e11998d7fe3f3cc754))
* remove the TypeScript front door, part 1 ([26e0dda](https://github.com/ExaDev/agent-shim/commit/26e0ddaeef8679cdfca9e878d1285dba2e3ccd3b))
* remove the TypeScript front door, part 2 ([91e5698](https://github.com/ExaDev/agent-shim/commit/91e5698f5de31d3f33f8ba5c1859db9d7016f765))
* remove the TypeScript front door, part 3 ([604f607](https://github.com/ExaDev/agent-shim/commit/604f6072109030175361d8c48248f2ac3536d761))
* remove the TypeScript launcher, resolver and agent reader ([1bc3bec](https://github.com/ExaDev/agent-shim/commit/1bc3bec3725880bbaf94c10c94db5c11dc7278d1))
* remove the TypeScript statusline, part 1 ([065b73d](https://github.com/ExaDev/agent-shim/commit/065b73d7090e90353e46da1ddc9672718419c190))
* remove the TypeScript statusline, part 2 ([f08b012](https://github.com/ExaDev/agent-shim/commit/f08b012dad5790cec63f07eed31903e3ce3c89e2))
* remove TypeScript providers, configuration and command helpers ([57780fc](https://github.com/ExaDev/agent-shim/commit/57780fc109ef7dd2754ed142ecdb43f7f092e82d))
* remove TypeScript supervision, headroom, MCP and update ([72eab30](https://github.com/ExaDev/agent-shim/commit/72eab308667fa218af0bef99c978670f8380907d))
* remove TypeScript usage, models and selection ([986cc2a](https://github.com/ExaDev/agent-shim/commit/986cc2ac67c5c7ae6390750f007fa55de0e467a5))

### Documentation

* **ci:** say cargo-deny accepts crates.io alone ([c944508](https://github.com/ExaDev/agent-shim/commit/c94450840f31e6e41d842c1f5ec39c95af49f865))
* **cli:** drop the stack trace setting no command reads ([c1d233a](https://github.com/ExaDev/agent-shim/commit/c1d233a0719a0336032788c97fdcc149eb042701))
* **core:** say the width tables are written by the xtask generator ([ee250d8](https://github.com/ExaDev/agent-shim/commit/ee250d82117cd77656ea081d12154ade638c0f89))
* describe agent-shim as the Rust workspace it is ([c903850](https://github.com/ExaDev/agent-shim/commit/c9038506e35e4e6fdc2e96ff76f5b66a46050a94))
* give the prerequisites their own section ([480648a](https://github.com/ExaDev/agent-shim/commit/480648a9d44210ede7c9cd95b380a3b942b94b55))
* name the capture decoder as it is run ([209a77e](https://github.com/ExaDev/agent-shim/commit/209a77e8bd516f589e0643871b541d18af4b5d97))
* **rust:** describe modules without naming the removed sources ([6c58294](https://github.com/ExaDev/agent-shim/commit/6c58294a48edca2932247fc6b2e5c7035baed904))
* state the prerequisites of installing and building ([fda4679](https://github.com/ExaDev/agent-shim/commit/fda467971a219c5619cd2de4dc5f390357487581))

### Build System

* **deny:** drop allowances nothing in the graph uses ([54464d6](https://github.com/ExaDev/agent-shim/commit/54464d685ed4a696101ef084f5bcfa0d3ddcf264))
* **deny:** drop the boundary of a crate nothing depends on ([9b7ace2](https://github.com/ExaDev/agent-shim/commit/9b7ace2adf8d8abd0a094aa123bffbfa13b42c92))
* link the Linux binaries against the glibc of Ubuntu 22.04 ([d08031c](https://github.com/ExaDev/agent-shim/commit/d08031c864fd0de25f01d3068047081c16cbbe6b))
* **scripts:** pass the test check's arguments to cargo ([1b55269](https://github.com/ExaDev/agent-shim/commit/1b5526948b0fa4f5430e94d72a6a197a9f095faf))

### Continuous Integration

* build, test and release from the Rust workspace alone ([1aa888e](https://github.com/ExaDev/agent-shim/commit/1aa888e57f6166eb6507dcbbbf61c01b52f78b88))
* release bot-merged bumps ([512bf32](https://github.com/ExaDev/agent-shim/commit/512bf32111e8fa05ca7ec195205b81083e37e024))
* **rust:** lint the workspace for Windows ([e636874](https://github.com/ExaDev/agent-shim/commit/e636874111aba64cc5eea4e7f5c6be989b5eeb32))

### Tests

* **ci:** run the Homebrew install and dial smoke steps over stand-ins ([40b7670](https://github.com/ExaDev/agent-shim/commit/40b76705592fc1a5a5c1845c6e188e5de96c0a2c))
* **cli:** cover the Codex launch refusals and binary lookup ([7867e56](https://github.com/ExaDev/agent-shim/commit/7867e562fbe4f36d2ee15512c6fdb19d0303b0cb))
* **cli:** cover the wording for an unreadable active identity ([cd476e8](https://github.com/ExaDev/agent-shim/commit/cd476e8de482acf31add05112ca02e4503e95f4a))
* **codex:** cover the status report, the quota windows and the listener words ([38d5c07](https://github.com/ExaDev/agent-shim/commit/38d5c07ab6f1dbedc75eccf0eed222c0a1dba524))
* **conformance:** replay recorded calls that name a rewritten key from the table ([35ffe5b](https://github.com/ExaDev/agent-shim/commit/35ffe5b21a93eecd2ea7a8223ac4f54b8f21612f))
* **conformance:** replay the Codex, Antigravity and headroom calls of agent-shim 18 ([11c04b6](https://github.com/ExaDev/agent-shim/commit/11c04b616839fa57d6a40a4fd613f29c3527cbc3))
* **conformance:** replay the front door's calls of agent-shim 18 ([48d90e7](https://github.com/ExaDev/agent-shim/commit/48d90e7799c9ecbfb14750e6c7b61df7db160cca))
* **conformance:** replay the provider catalogue and keep recorded values made up ([50af6eb](https://github.com/ExaDev/agent-shim/commit/50af6eb70c72daeefbf62cbf956266d9dc0bfa17))
* **doctor:** prove what the front door checks report ([c5e8eca](https://github.com/ExaDev/agent-shim/commit/c5e8ecab972f16b574e29fa0dd3a145c46511408))
* **door:** change a provider directory until its time shows it ([48c4fc0](https://github.com/ExaDev/agent-shim/commit/48c4fc0a2c44228e3f5ccdb2dd23b8a5af51f937))
* **door:** cover how the typed API reads a request body ([81ea0a7](https://github.com/ExaDev/agent-shim/commit/81ea0a7d72998d4ac48ed4fa2af36493c8730d7c))
* **door:** cover route overrides that change while the door serves ([b658fee](https://github.com/ExaDev/agent-shim/commit/b658fee447b8dfd0888e43f468e57e511d9c1d1d))
* **door:** cover sign-in refreshes, lineage bounds and the routing setting ([70ca878](https://github.com/ExaDev/agent-shim/commit/70ca878084986956349309889534d09e2126d83b))
* **door:** cover signals, handover and the remote-control credential store ([e31ee95](https://github.com/ExaDev/agent-shim/commit/e31ee95c87467bb32aea3b9cf83d394fd800c996))
* **door:** cover stored model lists, failed refreshes, agy logins and mints ([b045286](https://github.com/ExaDev/agent-shim/commit/b04528676bda934ec2e6dc8874be5d1aba0d198c))
* **door:** cover the names lock and rename guards of identity add and remove ([04f3177](https://github.com/ExaDev/agent-shim/commit/04f31778cf98a2e146777782411ed1aadb6d6f64))
* **door:** cover the quota, launch and name events ([3585aa2](https://github.com/ExaDev/agent-shim/commit/3585aa213ccd9f29f5cb060c5297211a45b6c90b))
* **door:** cover the writes, launches and mirrors of Remote Control ([f7a0757](https://github.com/ExaDev/agent-shim/commit/f7a0757e71ca8607459ef9f397925b92db9754d3))
* **door:** hold an answer whole until it is rewritten ([c5c9576](https://github.com/ExaDev/agent-shim/commit/c5c95761b2187c687d98805e2879eb3e04e294e6))
* **door:** hold the bytes and answers of an edited request ([bc969da](https://github.com/ExaDev/agent-shim/commit/bc969dacd14af72e661cb0733208ace3a24c93b9))
* **door:** hold the pass-through to what a server and its client are told ([69d667c](https://github.com/ExaDev/agent-shim/commit/69d667cc4a0db9253484863ca9603e0281aaf88a))
* **door:** hold the self-hosted Remote Control surface to its protocol ([f5d68a1](https://github.com/ExaDev/agent-shim/commit/f5d68a143f9ca8f7bb9a06e3a93a3951991e0735))
* **door:** hold the tracker and the answer to the captured question exchange ([18ef557](https://github.com/ExaDev/agent-shim/commit/18ef557a3327713d6a3e508ad65c9d89bd3f6d2a))
* **door:** hold which login, path and process a request reaches ([92b2d52](https://github.com/ExaDev/agent-shim/commit/92b2d5223be8a7abdc0d86b5d2124a62299932a4))
* **door:** prove a launch planned in the door blocks nothing ([a199325](https://github.com/ExaDev/agent-shim/commit/a1993251f033bd29204b2287c01ce474b69f8d21))
* **door:** prove the route an override is scoped by ([3e09929](https://github.com/ExaDev/agent-shim/commit/3e09929de0dae697cff81d88263fa8b4303f17e3))
* **door:** prove what the catalogue keeper refreshes, records and logs ([65e6870](https://github.com/ExaDev/agent-shim/commit/65e6870802a6cbcbce1623b5e1687357b9155461))
* **door:** wait for the serving state before reading what a door recorded ([a73b9f8](https://github.com/ExaDev/agent-shim/commit/a73b9f870489ab25961033cb89429622dd989142))
* **headroom:** cover rotated start logs and an earlier release's record ([b0b858c](https://github.com/ExaDev/agent-shim/commit/b0b858c45679ec51d52d411ebafb7231623e9851))
* hold what a refused launch leaves and where status is read ([febcc4a](https://github.com/ExaDev/agent-shim/commit/febcc4aa648d8ed0b0af782db4cb691dfb4a458b))
* **launcher:** prove what a launch decides from its surroundings ([7cbfed3](https://github.com/ExaDev/agent-shim/commit/7cbfed3b56c36a47493e23070043cec7f8168b96))
* **launcher:** prove when a launch goes through the front door ([ac60f32](https://github.com/ExaDev/agent-shim/commit/ac60f32f9c82ee5f730efb31ecb994d744b2bb6a))
* **mcp:** prove the question, answer and session event tools against a live door ([8aafafd](https://github.com/ExaDev/agent-shim/commit/8aafafdd63662c64f7fdc69d51ee4b52cf174c68))
* **parity:** compare help, usage errors and the refresh and update-check commands ([0330053](https://github.com/ExaDev/agent-shim/commit/03300537666e2eabffabebb3f88377e9023a50e2))
* **parity:** keep a background front door out of the client refresh scenario ([5159bdc](https://github.com/ExaDev/agent-shim/commit/5159bdc7d5427d96b81d771f4fafce8031404354))
* **provider:** prove what the provider commands show and refuse of a stored list ([8a41f5b](https://github.com/ExaDev/agent-shim/commit/8a41f5b488f30d3deebb565fc310f2840739b089))
* **provider:** prove whose login a refresh reads and that one door owns the list ([3038a01](https://github.com/ExaDev/agent-shim/commit/3038a01147cc1e5ee49cfebe34cc0b45ca2121ab))
* **rc:** follow session events from a door that ends, fails or forgets the cursor ([19af10e](https://github.com/ExaDev/agent-shim/commit/19af10e098d4c82b28734f5c4f6cea6a9cc863a6))
* stop two tests depending on the host's load and temp directory ([cbdf82c](https://github.com/ExaDev/agent-shim/commit/cbdf82c040fbe851d827150abf9df577f95e450a))
* write made-up tokens so the clean filter leaves them alone ([685cafb](https://github.com/ExaDev/agent-shim/commit/685cafb69c16ace64b6f551622c5218655104cff))
* **xtask:** compare a pool policy that matches by pattern ([13dade8](https://github.com/ExaDev/agent-shim/commit/13dade818a57d6988245eb6ecf11d66ee874cf65))
* **xtask:** compare Codex launches and sign-in commands in parity scenarios ([2b7bcf5](https://github.com/ExaDev/agent-shim/commit/2b7bcf5bd9fef696f4fb6224d7711ba06d93c51a))
* **xtask:** compare rc, mcp, front door and hook commands in parity scenarios ([80d7d2b](https://github.com/ExaDev/agent-shim/commit/80d7d2bec8269a1cb061efc0631c2168eb6f06fb))
* **xtask:** compare the native commands with the TypeScript ([4211008](https://github.com/ExaDev/agent-shim/commit/4211008520bcf02cef6764ef864466dbfcc71d71))
* **xtask:** compare the TypeScript itself in the parity task ([eeb947f](https://github.com/ExaDev/agent-shim/commit/eeb947ffb00f6871cb496b5eeaac2488e138a86a))
* **xtask:** cover pool ranking and unreadable state at launch ([f624e0c](https://github.com/ExaDev/agent-shim/commit/f624e0c06e4cac3bd9d2e899d4d0f9b5ea3be45e))
* **xtask:** give the identity scenarios a token no secret filter rewrites ([1db0788](https://github.com/ExaDev/agent-shim/commit/1db07887c7a5a8e170bec72d77bc3096198bd72c))
* **xtask:** give two parity scenarios entry keys the schema accepts ([7c9d226](https://github.com/ExaDev/agent-shim/commit/7c9d226d65d9aedaf0138157729b85cad066a54a))
* **xtask:** keep the parity scenarios in one file per command group ([0d735a7](https://github.com/ExaDev/agent-shim/commit/0d735a79df6bd559ab04563e7ff9c14c2ccba8dc))
* **xtask:** let parity scenarios launch a stand-in client ([8426bea](https://github.com/ExaDev/agent-shim/commit/8426bea0fdd405af64047bfdeed4a2b93ad52194))
* **xtask:** run the inspection, usage, session and daemon commands through the parity task ([04bf771](https://github.com/ExaDev/agent-shim/commit/04bf77144bc2291e69951ceb5fefc3f03a2809de))
* **xtask:** settle a resync farm's process id and write stdin lines at once on request ([6b8ba42](https://github.com/ExaDev/agent-shim/commit/6b8ba42316b848035f5072b64951e857038a4c7d))
* **xtask:** wait for a stdin scenario's replies instead of pausing for a fixed time ([afa6257](https://github.com/ExaDev/agent-shim/commit/afa625735d774a542ce0abd6776924fbd9d57c94))

### Styles

* **os:** format the descriptor receive call ([8d8368c](https://github.com/ExaDev/agent-shim/commit/8d8368cb3c3e8a46691e0e4acb7c58f40d74dd87))

## [18.3.3](https://github.com/ExaDev/agent-shim/compare/v18.3.2...v18.3.3) (2026-12-27)

### Bug Fixes

* **door:** answer the status reads without a blocking process-table read ([3b86cf8](https://github.com/ExaDev/agent-shim/commit/3b86cf80ce09010af06185b94d38307a73277959))

### Documentation

* **architecture:** list the new door source file ([67fe54b](https://github.com/ExaDev/agent-shim/commit/67fe54be9dec8c363d69b3f1cbf4ebc2b5e47d7a))

## [18.3.2](https://github.com/ExaDev/agent-shim/compare/v18.3.1...v18.3.2) (2026-12-26)

### Bug Fixes

* **launch:** release what a launch holds before a refusal exits ([20486be](https://github.com/ExaDev/agent-shim/commit/20486be3317736ad6574f9502d9933c93ad6d2aa))

### Documentation

* **architecture:** list the new refusal source file ([22b291b](https://github.com/ExaDev/agent-shim/commit/22b291b186530f6d06f724f89548a1b915343858))

## [18.3.1](https://github.com/ExaDev/agent-shim/compare/v18.3.0...v18.3.1) (2026-12-24)

### Build System

* **deps:** move hono and minimatch off releases with advisories ([7e5d849](https://github.com/ExaDev/agent-shim/commit/7e5d84998f49925f6e87d69739996707aa022575))

## [18.3.0](https://github.com/ExaDev/agent-shim/compare/v18.2.3...v18.3.0) (2026-12-23)

### Features

* **rust:** port remaining 7 published schemas to trilean-json-shape ([bca49f3](https://github.com/ExaDev/agent-shim/commit/bca49f335d9ef416cdcba341e6ed5c628908c47d))

### Bug Fixes

* **release:** carry Node in the Intel Homebrew formula ([8f203ed](https://github.com/ExaDev/agent-shim/commit/8f203edce3976ef6b4a3b34269eed5733d20a644))

### Build System

* **deps:** move off pnpm and es-toolkit releases with advisories ([09fef5a](https://github.com/ExaDev/agent-shim/commit/09fef5ad04d5ae2bfdb779d0a8ced52c7074c598))

### Tests

* **conformance:** capture Claude Code stream-json protocol fixtures from Agent SDK ([654aeb0](https://github.com/ExaDev/agent-shim/commit/654aeb0cdfeb508c2c725fbea9846a7fbd7f003b))
* **conformance:** port canonical JSON and 208 corpus format fixtures to Rust ([1c86975](https://github.com/ExaDev/agent-shim/commit/1c8697509d91f8776619a84345e99126d9703416))
* **conformance:** wire remaining referencesFact cases in Rust harness ([a23b3ad](https://github.com/ExaDev/agent-shim/commit/a23b3adfc96ad4386579fa06cb798caa93a85315))

## [18.2.3](https://github.com/ExaDev/agent-shim/compare/v18.2.2...v18.2.3) (2026-12-20)

### Documentation

* **readme:** document Codex CLI intro, canonical schemas, and identity env contract ([b6991a0](https://github.com/ExaDev/agent-shim/commit/b6991a07803b61c6ad17803acb6d6d16f0076ccc))

## [18.2.2](https://github.com/ExaDev/agent-shim/compare/v18.2.1...v18.2.2) (2026-12-18)

### Bug Fixes

* **frontdoor:** start no process-table read within a minimum interval of the last ([df1d1a1](https://github.com/ExaDev/agent-shim/commit/df1d1a184655937c56e97cf50468b8d53002a9f5)), references [#1138](https://github.com/ExaDev/agent-shim/issues/1138)

## [18.2.1](https://github.com/ExaDev/agent-shim/compare/v18.2.0...v18.2.1) (2026-12-17)

### Bug Fixes

* **frontdoor:** coalesce transcript reads and batch rc.status route lookups ([b6d35a8](https://github.com/ExaDev/agent-shim/commit/b6d35a8151b80fcbb728e1600014b47a41fed4c8))

## [18.2.0](https://github.com/ExaDev/agent-shim/compare/v18.1.0...v18.2.0) (2026-12-16)

### Features

* **schema:** use canonical raw GitHub schema URLs and export identity env constants ([#1107](https://github.com/ExaDev/agent-shim/issues/1107)) ([90543cc](https://github.com/ExaDev/agent-shim/commit/90543cc7c20265a871670f455382a0cb18ed6ffc))

## [18.1.0](https://github.com/ExaDev/agent-shim/compare/v18.0.4...v18.1.0) (2026-12-15)

### Features

* **frontdoor:** set a Remote Control session's claude.ai title with frontdoor rc rename ([92b9a1f](https://github.com/ExaDev/agent-shim/commit/92b9a1f5688d903000245a2cef025e4865cdca1f))

### Bug Fixes

* **rust:** list frontdoor rc rename in the command table ([44cc3df](https://github.com/ExaDev/agent-shim/commit/44cc3dfcbc550a5f5a6ba45492b7c336788157cf))

### Tests

* **conformance:** record the help of frontdoor rc rename ([42c3266](https://github.com/ExaDev/agent-shim/commit/42c3266c25a84021bd35771b702c294108b39990))

## [18.0.4](https://github.com/ExaDev/agent-shim/compare/v18.0.3...v18.0.4) (2026-12-12)

### Code Refactoring

* read model identity, tiers and families through the Rust rules ([4ab23df](https://github.com/ExaDev/agent-shim/commit/4ab23dff8b1dd94f671323c7abd10940fe27eed2))

## [18.0.3](https://github.com/ExaDev/agent-shim/compare/v18.0.2...v18.0.3) (2026-12-12)

### Code Refactoring

* choose a virtual model's member through the Rust selection engine ([173359a](https://github.com/ExaDev/agent-shim/commit/173359a4fdfe17a014813d46ba5184b2015b4bd3))

## [18.0.2](https://github.com/ExaDev/agent-shim/compare/v18.0.1...v18.0.2) (2026-12-11)

### Code Refactoring

* read names and labels through Rust's name rules and the identity schema ([f0f8ccd](https://github.com/ExaDev/agent-shim/commit/f0f8ccdad8bddf902bcc910b3347943efe5d710c))

## [18.0.1](https://github.com/ExaDev/agent-shim/compare/v18.0.0...v18.0.1) (2026-12-11)

### Bug Fixes

* retry npm publish when the transparency log fails with a server error ([09ea0c4](https://github.com/ExaDev/agent-shim/commit/09ea0c487b0e4a4fc3bf85f4e15485de619f8b6d)), closes [#1089](https://github.com/ExaDev/agent-shim/issues/1089)

## [18.0.0](https://github.com/ExaDev/agent-shim/compare/v17.0.0...v18.0.0) (2026-12-11)

### ⚠ BREAKING CHANGES

* `ResolvedStatuslineSchema` is no longer exported, and an
  undrawable combination of resolved settings is a `ConfigParseError` with the
  shape's messages where it was a `ZodError` with Zod's.

### Code Refactoring

* derive the resolved statusline and the keys listing from the Rust types ([c634fab](https://github.com/ExaDev/agent-shim/commit/c634fabca16ef5afe5dd9ea3695268998e92d1e3))

## [17.0.0](https://github.com/ExaDev/agent-shim/compare/v16.0.1...v17.0.0) (2026-12-11)

### ⚠ BREAKING CHANGES

* an invalid statusline layer is refused with a
  `ConfigParseError` and the shape's messages, where it was a `ZodError` with
  Zod's, and `StatuslineSchema` is no longer exported.

### Code Refactoring

* read the statusline settings of a layer through the schema the Rust type writes ([7a33827](https://github.com/ExaDev/agent-shim/commit/7a33827598f5112054eee0ecbd8843d85a691dd2))

## [16.0.1](https://github.com/ExaDev/agent-shim/compare/v16.0.0...v16.0.1) (2026-12-11)

### Code Refactoring

* read the parts of a configuration file through the file's own schema ([87c44d5](https://github.com/ExaDev/agent-shim/commit/87c44d52a7dabf5427a687aea506c2b565fee6ea))

### Styles

* wrap the picker model message the way rustfmt writes it ([8c9b9cb](https://github.com/ExaDev/agent-shim/commit/8c9b9cba7bd705f55f7b64b6ce2720d4c28b2b8d))

## [16.0.0](https://github.com/ExaDev/agent-shim/compare/v15.17.0...v16.0.0) (2026-12-11)

### ⚠ BREAKING CHANGES

* the paths a configuration file is refused at, and the
  messages that name them, are the json-shape validator's and no longer Zod's.
  A refusal that Zod reported at an object (an unknown key) is reported at the
  key, and a union reports where its alternatives disagree.
  The published schemas and the library's `*Schema` exports keep their names,
  and what a file may hold is unchanged.

  The Zod definitions of the nine configuration schemas, and the fragments only
  they used, are deleted from `src/config/schema.ts`.
  Their names are the generated schemas of `wasm/schemas.js`, which read a
  document with the one wasm validator and answer `safeParse` and `parse` as the
  callers expect, and their types are the declarations json-shape writes.
  Callers import them from the generated module directly.

  The shared plumbing takes any reader that answers `safeParse`: loading,
  storing, patching and the unknown-key tolerance, which now reads the kind of
  an issue and no longer Zod's `unrecognized_keys` code.
  `readerOfZod` adapts the schemas that are still Zod's (route overrides, the
  headroom and front-door state, the shim record) until they move.

  Two limits Zod counted differently are made equal and pinned in the corpus:
  an identity label is counted in characters, not UTF-16 code units, and a
  provider's base URL keeps its two messages (a scheme that is not http or
  https, and port 0).
  The reader keeps the keys of a document in the order it wrote them, which is
  what orders the entries of a file.

### Features

* read every configuration file through the schemas the Rust types write ([67ec385](https://github.com/ExaDev/agent-shim/commit/67ec3854622692c14519ab2d942534fbce8b5ee9))

### Tests

* account for the schema tests that left with the Zod schemas ([ee02e12](https://github.com/ExaDev/agent-shim/commit/ee02e12c5e1a97246c42fe7947d3d97911be88c5))

## [15.17.0](https://github.com/ExaDev/agent-shim/compare/v15.16.0...v15.17.0) (2026-12-11)

### Features

* report every configuration issue with its message and kind ([deea4c4](https://github.com/ExaDev/agent-shim/commit/deea4c4412716fe4f91fba73eb33d4df3b33ea98))

## [15.16.0](https://github.com/ExaDev/agent-shim/compare/v15.15.0...v15.16.0) (2026-12-11)

### Features

* define the category classification as json-shape types ([449b74e](https://github.com/ExaDev/agent-shim/commit/449b74efbbd9613b78773bf48e56307a9844a26a))

### Bug Fixes

* write the shared definitions of the schemas in the order the types register them ([a423414](https://github.com/ExaDev/agent-shim/commit/a423414a2f4e4e426b78bb9a1969b4038a5f87c3))

## [15.15.0](https://github.com/ExaDev/agent-shim/compare/v15.14.0...v15.15.0) (2026-12-10)

### Features

* generate a Standard Schema for each configuration schema from the Rust types ([92aece7](https://github.com/ExaDev/agent-shim/commit/92aece7d14366fc39995891ac88460dbe30a99ad))

## [15.14.0](https://github.com/ExaDev/agent-shim/compare/v15.13.0...v15.14.0) (2026-12-10)

### Features

* publish the configuration schemas written from the types that read them ([d5f6253](https://github.com/ExaDev/agent-shim/commit/d5f62536b24506e5d5293183bdb12cf30920a82f))

## [15.13.0](https://github.com/ExaDev/agent-shim/compare/v15.12.0...v15.13.0) (2026-12-09)

### Features

* write the configuration schemas from the types that read them ([186c904](https://github.com/ExaDev/agent-shim/commit/186c904e468c71c5af11f076b179311b7bb684d8))

## [15.12.0](https://github.com/ExaDev/agent-shim/compare/v15.11.0...v15.12.0) (2026-12-09)

### Features

* define providers as json-shape types ([e29cf8b](https://github.com/ExaDev/agent-shim/commit/e29cf8b8985cf820b55313858cca8f8f205686b2))

## [15.11.0](https://github.com/ExaDev/agent-shim/compare/v15.10.0...v15.11.0) (2026-12-09)

### Features

* define the global configuration as json-shape types ([557b65d](https://github.com/ExaDev/agent-shim/commit/557b65debe0b3984dddb7e030c19bf54c7de9b8c))

## [15.10.0](https://github.com/ExaDev/agent-shim/compare/v15.9.0...v15.10.0) (2026-12-09)

### Features

* define profiles, directory rules and project files as json-shape types ([b049517](https://github.com/ExaDev/agent-shim/commit/b049517f11aa64c669e7840ceabe43f67badff5e))

## [15.9.0](https://github.com/ExaDev/agent-shim/compare/v15.8.0...v15.9.0) (2026-12-09)

### Features

* define identities and their names as json-shape types ([5c24d21](https://github.com/ExaDev/agent-shim/commit/5c24d2145a101ccabd6ecc829f96e5b3f31cf4bb))

## [15.8.0](https://github.com/ExaDev/agent-shim/compare/v15.7.0...v15.8.0) (2026-12-09)

### Features

* define the credential blocks as json-shape types ([5f283a6](https://github.com/ExaDev/agent-shim/commit/5f283a678a4b4837063c9ebea1bb0ba02028733c))

## [15.7.0](https://github.com/ExaDev/agent-shim/compare/v15.6.0...v15.7.0) (2026-12-09)

### Features

* define the models blocks as json-shape types ([b6b68b4](https://github.com/ExaDev/agent-shim/commit/b6b68b48741a32c3e9ba00fc1e834d832814e8ae)), references [#850](https://github.com/ExaDev/agent-shim/issues/850) [#850](https://github.com/ExaDev/agent-shim/issues/850)

## [15.6.0](https://github.com/ExaDev/agent-shim/compare/v15.5.0...v15.6.0) (2026-12-09)

### Features

* define the category map and entries as json-shape types ([95dc55d](https://github.com/ExaDev/agent-shim/commit/95dc55d3215520e0c8575b240b543c3a03090a81)), references [#850](https://github.com/ExaDev/agent-shim/issues/850) [#850](https://github.com/ExaDev/agent-shim/issues/850)

## [15.5.0](https://github.com/ExaDev/agent-shim/compare/v15.4.0...v15.5.0) (2026-12-08)

### Features

* validate a configuration document through the wasm build ([f38fa36](https://github.com/ExaDev/agent-shim/commit/f38fa3619a35ac1534b5a76667921ce27dbc12da)), references [#850](https://github.com/ExaDev/agent-shim/issues/850)

## [15.4.0](https://github.com/ExaDev/agent-shim/compare/v15.3.0...v15.4.0) (2026-12-08)

### Features

* parse providers in Rust with the paths Zod refuses them at ([f20755f](https://github.com/ExaDev/agent-shim/commit/f20755f2b36b82ecb139e574dabaaca85b71a0df)), references [#850](https://github.com/ExaDev/agent-shim/issues/850)

## [15.3.0](https://github.com/ExaDev/agent-shim/compare/v15.2.0...v15.3.0) (2026-12-08)

### Features

* parse the global configuration in Rust with the paths Zod refuses it at ([ce8d9f3](https://github.com/ExaDev/agent-shim/commit/ce8d9f36d1094ef2786a6421d0b5407799c3bec0)), references [#850](https://github.com/ExaDev/agent-shim/issues/850)

## [15.2.0](https://github.com/ExaDev/agent-shim/compare/v15.1.0...v15.2.0) (2026-12-08)

### Features

* parse identities and credentials in Rust with the paths Zod refuses them at ([d39a340](https://github.com/ExaDev/agent-shim/commit/d39a3403ee9863dcae1ae51349f9e4e09557b7cd)), references [#850](https://github.com/ExaDev/agent-shim/issues/850)
* parse profiles, directory rules and project files in Rust with the paths Zod refuses them at ([034f343](https://github.com/ExaDev/agent-shim/commit/034f34321a1f254af49f1dfee0a1cf82b8197ee4)), references [#850](https://github.com/ExaDev/agent-shim/issues/850)

### Tests

* record where the composite configuration schemas refuse a document ([e9cd59c](https://github.com/ExaDev/agent-shim/commit/e9cd59cd9f5c3a52199048229b62950546f157a5)), references [#850](https://github.com/ExaDev/agent-shim/issues/850)

## [15.1.0](https://github.com/ExaDev/agent-shim/compare/v15.0.10...v15.1.0) (2026-12-08)

### Features

* parse entries and category maps in Rust with the paths Zod refuses them at ([3125865](https://github.com/ExaDev/agent-shim/commit/3125865872748b34cab9c3d3d60731bd568590ec)), references [#850](https://github.com/ExaDev/agent-shim/issues/850)

### Tests

* record what the configuration schemas return and where they refuse ([d30a418](https://github.com/ExaDev/agent-shim/commit/d30a418cf4c256acd884cf5f33fb45df36e8d1a3))

## [15.0.10](https://github.com/ExaDev/agent-shim/compare/v15.0.9...v15.0.10) (2026-12-08)

### Code Refactoring

* take the category classifier from the Rust crate ([10b6f61](https://github.com/ExaDev/agent-shim/commit/10b6f61d294abe19b82b0faf13c89aef45cca648))

## [15.0.9](https://github.com/ExaDev/agent-shim/compare/v15.0.8...v15.0.9) (2026-12-08)

### Bug Fixes

* record the walk policy against a home the corpus scrub accepts ([38f56b6](https://github.com/ExaDev/agent-shim/commit/38f56b61a6ad3de86944cdd9c0adc0f99677e1b7))

### Code Refactoring

* take the walk policy from the Rust crate ([de4142b](https://github.com/ExaDev/agent-shim/commit/de4142b9f381867c156461c8007b9c6cedfdb991))

## [15.0.8](https://github.com/ExaDev/agent-shim/compare/v15.0.7...v15.0.8) (2026-12-08)

### Code Refactoring

* take the condition evaluator from the Rust crate, with the host's regular expressions ([b792e91](https://github.com/ExaDev/agent-shim/commit/b792e91956c3c87d4b7314334bc78afdb6082f76))

### Tests

* record the pool, request and provider facts of a condition, and decode them in Rust ([5dcbc82](https://github.com/ExaDev/agent-shim/commit/5dcbc82256c463008e67e6695dad7f9dd3e6623e))

## [15.0.7](https://github.com/ExaDev/agent-shim/compare/v15.0.6...v15.0.7) (2026-12-08)

### Code Refactoring

* take the profile chain and the reconciliation plan from the Rust crate ([860f22d](https://github.com/ExaDev/agent-shim/commit/860f22d1abcfb2aa5c9b6b037c252d20afcf7f2b))

## [15.0.6](https://github.com/ExaDev/agent-shim/compare/v15.0.5...v15.0.6) (2026-12-07)

### Code Refactoring

* take the cascade flattening, decisions and farm plan from the Rust crate ([25df902](https://github.com/ExaDev/agent-shim/commit/25df902057837f299c4365c2adf4c1fc6d08e6ec))

### Tests

* account for the corpus cases the TypeScript runner no longer runs ([bc05785](https://github.com/ExaDev/agent-shim/commit/bc057859cc388f4b8ff7175597f7adbfbb58f212))

## [15.0.5](https://github.com/ExaDev/agent-shim/compare/v15.0.4...v15.0.5) (2026-12-07)

### Bug Fixes

* take the cascade's profiles in the shape the corpus gives them ([e215be4](https://github.com/ExaDev/agent-shim/commit/e215be461e7f801c2cf132fc4cbc5708bac0358d))

### Code Refactoring

* take the cascade assembly from the Rust crate ([3857b3d](https://github.com/ExaDev/agent-shim/commit/3857b3d16f5576d0630012a1016d6d2f0eebebdd))

## [15.0.4](https://github.com/ExaDev/agent-shim/compare/v15.0.3...v15.0.4) (2026-12-07)

### Code Refactoring

* take the resolver's pure leaf functions from the Rust crate ([240bd16](https://github.com/ExaDev/agent-shim/commit/240bd16b5b7ad5e9a1d4bc1adfd640af416c1348))

## [15.0.3](https://github.com/ExaDev/agent-shim/compare/v15.0.2...v15.0.3) (2026-12-07)

### Code Refactoring

* take the legacy-name rules from the Rust crate ([33bbb45](https://github.com/ExaDev/agent-shim/commit/33bbb45027171fff9e22f393d2a3a50305353d56))

## [15.0.2](https://github.com/ExaDev/agent-shim/compare/v15.0.1...v15.0.2) (2026-12-07)

### Bug Fixes

* **deps:** take serde_json 1.0.157 for RUSTSEC-2026-0649 ([93e5d34](https://github.com/ExaDev/agent-shim/commit/93e5d341f925d9e75c29bb94e7e74d48eb25fa70))

## [15.0.1](https://github.com/ExaDev/agent-shim/compare/v15.0.0...v15.0.1) (2026-12-07)

### Code Refactoring

* take the choice of the state root from the Rust crate ([14ccb4b](https://github.com/ExaDev/agent-shim/commit/14ccb4b8fef863a775ad3e37fdd32b98c67f4d14))

## [15.0.0](https://github.com/ExaDev/agent-shim/compare/v14.31.2...v15.0.0) (2026-12-07)

### ⚠ BREAKING CHANGES

* the package no longer ships CommonJS. dist/index.cjs, the
  require condition, main and the CommonJS bin dist/cli.cjs are gone; the bin
  is dist/cli.mjs and the library is imported, or loaded with require() on a
  Node that can require an ES module (the supported floor can).

### Features

* publish the package as ES modules only ([d210b22](https://github.com/ExaDev/agent-shim/commit/d210b2270b86c6eaff8bfc180a9cb86f59c16bbb)), references [#init](https://github.com/ExaDev/agent-shim/issues/init)

## [14.31.2](https://github.com/ExaDev/agent-shim/compare/v14.31.1...v14.31.2) (2026-12-07)

### Code Refactoring

* take the layout of the state root from the Rust crate ([87a902f](https://github.com/ExaDev/agent-shim/commit/87a902f4b14bc8f9988cde066a3c63a84d138250))

## [14.31.1](https://github.com/ExaDev/agent-shim/compare/v14.31.0...v14.31.1) (2026-12-07)

### Code Refactoring

* take the name rules from the wasm binding of the Rust crate ([d44e98b](https://github.com/ExaDev/agent-shim/commit/d44e98b85264ff5912f1d670e2f9032c1957047f)), references [#init](https://github.com/ExaDev/agent-shim/issues/init)

## [14.31.0](https://github.com/ExaDev/agent-shim/compare/v14.30.5...v14.31.0) (2026-12-06)

### Features

* read configuration files as JSON without cosmiconfig ([c48cb56](https://github.com/ExaDev/agent-shim/commit/c48cb56f5ffe39d7be82b587e2aa8a0b29607647)), references [#852](https://github.com/ExaDev/agent-shim/issues/852)

### Bug Fixes

* list the base of a pull request against its own dependencies ([42b3bbe](https://github.com/ExaDev/agent-shim/commit/42b3bbe50edbf3ce14f6192a91787b4a394fdd04))

## [14.30.5](https://github.com/ExaDev/agent-shim/compare/v14.30.4...v14.30.5) (2026-12-06)

### Bug Fixes

* **rust:** accept the sessions a remote-control grant covers ([0b4ad20](https://github.com/ExaDev/agent-shim/commit/0b4ad205a4806afc68a6da93641ba74d51961a70))

## [14.30.4](https://github.com/ExaDev/agent-shim/compare/v14.30.3...v14.30.4) (2026-12-06)

### Bug Fixes

* run as the claude launcher when the native binary was invoked as claude ([788d037](https://github.com/ExaDev/agent-shim/commit/788d03738c8c02081d72f3e7a3b606c2156a2236))

## [14.30.3](https://github.com/ExaDev/agent-shim/compare/v14.30.2...v14.30.3) (2026-12-06)

### Bug Fixes

* install the claude shim beside the native binary a call entered through ([c276071](https://github.com/ExaDev/agent-shim/commit/c2760716f8747d297715910c3fb5d395b50d119c))

### Continuous Integration

* check the claude shim lands beside the binary in the Windows smoke tests ([3f50a6c](https://github.com/ExaDev/agent-shim/commit/3f50a6c2cc8948020313ad0bd6f88af2a4c9c8c7))

## [14.30.2](https://github.com/ExaDev/agent-shim/compare/v14.30.1...v14.30.2) (2026-12-06)

### Bug Fixes

* **rust:** report the version the package is published under ([5821bdb](https://github.com/ExaDev/agent-shim/commit/5821bdb953ed4efc5e30ffc2614280792db99455))

## [14.30.1](https://github.com/ExaDev/agent-shim/compare/v14.30.0...v14.30.1) (2026-12-06)

### Bug Fixes

* **rust:** answer the statusline natively for an identity with a credential ([f30caa1](https://github.com/ExaDev/agent-shim/commit/f30caa1544f2a57878c4ccf4c862ab422697d37c))

## [14.30.0](https://github.com/ExaDev/agent-shim/compare/v14.29.6...v14.30.0) (2026-12-06)

### Features

* **release:** ship the native binary as the release asset ([d717887](https://github.com/ExaDev/agent-shim/commit/d717887ac87183d10be494a7e7eb3ffc944e5f24)), references [#860](https://github.com/ExaDev/agent-shim/issues/860)

### Bug Fixes

* **rust:** compile the native binary on Windows ([8f3bd56](https://github.com/ExaDev/agent-shim/commit/8f3bd56c1e981500ff5204d4e2a7d0bc7ec0146c))

## [14.29.6](https://github.com/ExaDev/agent-shim/compare/v14.29.5...v14.29.6) (2026-12-06)

### Bug Fixes

* **frontdoor:** hold a Remote Control session for the heartbeat interval its worker announced ([092eee7](https://github.com/ExaDev/agent-shim/commit/092eee75d45057fc39c8d642262851847600fd72)), references [#722](https://github.com/ExaDev/agent-shim/issues/722) [#1007](https://github.com/ExaDev/agent-shim/issues/1007)

## [14.29.5](https://github.com/ExaDev/agent-shim/compare/v14.29.4...v14.29.5) (2026-12-05)

### Documentation

* **contracts:** record the cross-login artifact and connector results observed through the door ([0f089a2](https://github.com/ExaDev/agent-shim/commit/0f089a2d6403ace597446d64ff974e6e84483a77))

## [14.29.4](https://github.com/ExaDev/agent-shim/compare/v14.29.3...v14.29.4) (2026-12-05)

### Bug Fixes

* **artifacts:** route every slug-carrying MCP tool to the artifact's owner ([1d62d87](https://github.com/ExaDev/agent-shim/commit/1d62d87057e4a90767b38bc616646985c60d1efb))
* **artifacts:** say so when a lender's artifact list cannot be read ([8e2f558](https://github.com/ExaDev/agent-shim/commit/8e2f558804bc6e984af003d8d12e7254024b4795))

### Documentation

* **contracts:** record the user-agent gate on the artifact MCP route and the live owner routing ([6a97bb1](https://github.com/ExaDev/agent-shim/commit/6a97bb144707e9417df584d0551711aaf2437900))

## [14.29.3](https://github.com/ExaDev/agent-shim/compare/v14.29.2...v14.29.3) (2026-12-05)

### Bug Fixes

* **frontdoor:** keep a mirror across a session's quiet spells and archive mirrors on door stop ([5d34ee2](https://github.com/ExaDev/agent-shim/commit/5d34ee2ec839ba958e0769ecbb48883a5eb42c19))

## [14.29.2](https://github.com/ExaDev/agent-shim/compare/v14.29.1...v14.29.2) (2026-12-05)

### Bug Fixes

* **frontdoor:** title each Remote Control mirror with its source session's name ([2864ebd](https://github.com/ExaDev/agent-shim/commit/2864ebde958612b7255a8a9e63908be9048afd6b))

## [14.29.1](https://github.com/ExaDev/agent-shim/compare/v14.29.0...v14.29.1) (2026-12-05)

### Bug Fixes

* **connectors:** keep a lender's real connector ids so Claude Code lists them ([f32e961](https://github.com/ExaDev/agent-shim/commit/f32e961eb38d4c02801bd0e6a2bd0fa6a7bd8b7d))

## [14.29.0](https://github.com/ExaDev/agent-shim/compare/v14.28.5...v14.29.0) (2026-12-04)

### Features

* **identity:** scope a remote-control grant to the sessions it names ([4c09a0b](https://github.com/ExaDev/agent-shim/commit/4c09a0be435d8ebcfd0d718b7ec69cb5dc5282da))

### Bug Fixes

* **rust:** render the grant and revoke help with the session scope options ([2804b84](https://github.com/ExaDev/agent-shim/commit/2804b84709424b2882c3ef063ad10ca915b37746))

### Tests

* **conformance:** record the grant and revoke help with the session scope options ([a6a1052](https://github.com/ExaDev/agent-shim/commit/a6a1052c62427bc88d8a5e6a71188a33a7845fef))
* **rc:** keep the controller lookup test under its original name ([15ae402](https://github.com/ExaDev/agent-shim/commit/15ae402fc9bf5dc02d21283bef153592710809b5))

## [14.28.5](https://github.com/ExaDev/agent-shim/compare/v14.28.4...v14.28.5) (2026-12-04)

### Bug Fixes

* **artifacts:** merge a lender's artifacts into the list the service really sends ([42e683c](https://github.com/ExaDev/agent-shim/commit/42e683c25c34d993827fba3bd2855e27ec3267de))
* **frontdoor:** merge a lender's connectors using the identity the admission names ([40aefed](https://github.com/ExaDev/agent-shim/commit/40aefed84a4c92add72c0dbf34d92ffd109050e8))
* **frontdoor:** stop the Remote Control mirror retrying a failing upstream forever ([612be89](https://github.com/ExaDev/agent-shim/commit/612be89e760be1e740a1cce3301031fd77372eae)), references [#930](https://github.com/ExaDev/agent-shim/issues/930)

### Tests

* **artifacts:** keep the duplicated-slug merge test under its original name ([591e005](https://github.com/ExaDev/agent-shim/commit/591e00522e3c79531bc07160a1b3d4fb1b8e2307))
* **rust:** name one source file for the legacy cases ([83f343f](https://github.com/ExaDev/agent-shim/commit/83f343ff0e283494a2d67cd1c38219f82675e2dd)), references [#860](https://github.com/ExaDev/agent-shim/issues/860)

## [14.28.4](https://github.com/ExaDev/agent-shim/compare/v14.28.3...v14.28.4) (2026-12-04)

### Documentation

* **contracts:** record that the REST frame routes answer only the real client ([0acb24d](https://github.com/ExaDev/agent-shim/commit/0acb24d6a1e4f024d6840b53af5e6f5a5e0b5be6))
* **contracts:** record the observed answers for cross-login artifacts and Remote Control mirrors ([7020b18](https://github.com/ExaDev/agent-shim/commit/7020b1829d54edeb9ff61f7f3e748cc13c25a366))

## [14.28.3](https://github.com/ExaDev/agent-shim/compare/v14.28.2...v14.28.3) (2026-12-04)

### Bug Fixes

* **frontdoor:** rewrite tool_reference items to text for providers that reject them ([fd87676](https://github.com/ExaDev/agent-shim/commit/fd87676d36681f8974227c6a77b3edab5faaa5d0))

## [14.28.2](https://github.com/ExaDev/agent-shim/compare/v14.28.1...v14.28.2) (2026-12-04)

### Bug Fixes

* **artifacts:** replay the MCP method and name headers to a lender ([0f34b17](https://github.com/ExaDev/agent-shim/commit/0f34b1760e232e16900d03f28376b848a8d43049))

## [14.28.1](https://github.com/ExaDev/agent-shim/compare/v14.28.0...v14.28.1) (2026-12-04)

### Bug Fixes

* **frontdoor:** read the bridge's worker epoch when the service sends it as a string ([d2feb90](https://github.com/ExaDev/agent-shim/commit/d2feb90abebbba5635f8b39b0e3f6a1a52ee8366))

### Tests

* **rust:** write the configuration schema cases with the ordered object form ([5368bb4](https://github.com/ExaDev/agent-shim/commit/5368bb483a1929a8566530b92fd77f64b806854d)), references [#849](https://github.com/ExaDev/agent-shim/issues/849)

## [14.28.0](https://github.com/ExaDev/agent-shim/compare/v14.27.0...v14.28.0) (2026-12-04)

### Features

* **frontdoor:** mirror a real-login session to each login that granted remote-control ([4b8261d](https://github.com/ExaDev/agent-shim/commit/4b8261d7b9b7e8ba4dd4f403f8d20e5e0fa96245)), references [#930](https://github.com/ExaDev/agent-shim/issues/930)

## [14.27.0](https://github.com/ExaDev/agent-shim/compare/v14.26.0...v14.27.0) (2026-12-04)

### Features

* **frontdoor:** lend a login's artifacts to another identity's sessions ([e293f50](https://github.com/ExaDev/agent-shim/commit/e293f502c5f72e6f10d7c8cb5a00d72ca5343166)), references [#931](https://github.com/ExaDev/agent-shim/issues/931)

### Tests

* **conformance:** record every command's help and usage errors ([be16f77](https://github.com/ExaDev/agent-shim/commit/be16f7756b50824ff0ed3052d8d3d49181eeee0b)), references [#859](https://github.com/ExaDev/agent-shim/issues/859)
* **conformance:** record suggestions, short flag groups and help forms ([c399e1e](https://github.com/ExaDev/agent-shim/commit/c399e1ea1f85bcaec983df8dc65cccc9acf850ad)), references [#859](https://github.com/ExaDev/agent-shim/issues/859)
* **conformance:** write the message corpus ids in lower case ([1e1b957](https://github.com/ExaDev/agent-shim/commit/1e1b95701c8512cffbaba32a39636683fc8a61f2)), references [#844](https://github.com/ExaDev/agent-shim/issues/844)

## [14.26.0](https://github.com/ExaDev/agent-shim/compare/v14.25.2...v14.26.0) (2026-12-03)

### Features

* **frontdoor:** mirror a self-hosted session to each login that granted remote-control ([2d8194d](https://github.com/ExaDev/agent-shim/commit/2d8194d3d94c26078bb63e8ef2562398c5fcd536)), references [#930](https://github.com/ExaDev/agent-shim/issues/930)
* **frontdoor:** relay a session to a mirror session under another login ([a30b93a](https://github.com/ExaDev/agent-shim/commit/a30b93ac7ad8f6a378a0a934174ad7e5ffc9f155)), references [#930](https://github.com/ExaDev/agent-shim/issues/930)
* **frontdoor:** speak the Remote Control worker protocol upstream under a login ([d6c1eb6](https://github.com/ExaDev/agent-shim/commit/d6c1eb6687e190d53e211db23df588d980cea92c)), references [#930](https://github.com/ExaDev/agent-shim/issues/930)

## [14.25.2](https://github.com/ExaDev/agent-shim/compare/v14.25.1...v14.25.2) (2026-12-03)

### Documentation

* **contracts:** record the observed answers for lent tool surfaces and web search ([0deb2c3](https://github.com/ExaDev/agent-shim/commit/0deb2c3744304741755f6654386226d6866a5ead)), references [#932](https://github.com/ExaDev/agent-shim/issues/932)

## [14.25.1](https://github.com/ExaDev/agent-shim/compare/v14.25.0...v14.25.1) (2026-12-03)

### Bug Fixes

* **frontdoor:** read a lender's login without blocking the door's event loop ([9030e63](https://github.com/ExaDev/agent-shim/commit/9030e63d7dcbd5acacbc03179de6a43e37b2042d)), references [#932](https://github.com/ExaDev/agent-shim/issues/932)

## [14.25.0](https://github.com/ExaDev/agent-shim/compare/v14.24.0...v14.25.0) (2026-12-03)

### Features

* **rc:** verify the goal, compaction and turn verbs on Claude Code 2.1.335 ([31b9edb](https://github.com/ExaDev/agent-shim/commit/31b9edb4e2ae21d204cad4ab864cce2ae8e418e0))

### Tests

* **conformance:** record the statusline's display widths from string-width ([fd2530f](https://github.com/ExaDev/agent-shim/commit/fd2530fcf4c9a7f961d71c8e522fa040ae6aa292)), references [#844](https://github.com/ExaDev/agent-shim/issues/844)

## [14.24.0](https://github.com/ExaDev/agent-shim/compare/v14.23.0...v14.24.0) (2026-12-03)

### Features

* **frontdoor:** log each request served on a lender's login ([eb50488](https://github.com/ExaDev/agent-shim/commit/eb504882dd5dede9cdf951eb9c98f6be7f1878b4)), references [#932](https://github.com/ExaDev/agent-shim/issues/932)

## [14.23.0](https://github.com/ExaDev/agent-shim/compare/v14.22.0...v14.23.0) (2026-12-03)

### Features

* **frontdoor:** archive and unarchive an ended Remote Control session ([8d88d86](https://github.com/ExaDev/agent-shim/commit/8d88d86c062460a13aa26fef8984052cf905bb5d)), references [#956](https://github.com/ExaDev/agent-shim/issues/956)

## [14.22.0](https://github.com/ExaDev/agent-shim/compare/v14.21.0...v14.22.0) (2026-12-02)

### Features

* **frontdoor:** serve Claude Code's web-search side call under a chosen lender login ([efb0bb9](https://github.com/ExaDev/agent-shim/commit/efb0bb9ef9f1ff84ffb40afc42be77709f75c81d)), references [#932](https://github.com/ExaDev/agent-shim/issues/932)

## [14.21.0](https://github.com/ExaDev/agent-shim/compare/v14.20.1...v14.21.0) (2026-12-02)

### Features

* **frontdoor:** report a session's server-side state in rc status ([5ed16c5](https://github.com/ExaDev/agent-shim/commit/5ed16c589cf11f2108876421f4cf59fdb4cf032a)), references [#959](https://github.com/ExaDev/agent-shim/issues/959) [#956](https://github.com/ExaDev/agent-shim/issues/956)
* **frontdoor:** serve first-party tool surfaces under a chosen lender login ([2793c26](https://github.com/ExaDev/agent-shim/commit/2793c2605b0f8f14eb6fe88aa31b7d1d30b0db6e)), references [#932](https://github.com/ExaDev/agent-shim/issues/932)

## [14.20.1](https://github.com/ExaDev/agent-shim/compare/v14.20.0...v14.20.1) (2026-12-02)

### Bug Fixes

* refuse a launch started by the program a launch just ran ([29eba04](https://github.com/ExaDev/agent-shim/commit/29eba04144b94531db54a6ef20bf320b5c201601))

### Documentation

* drop the Quick start's repeat of the shim instruction ([efeb8f3](https://github.com/ExaDev/agent-shim/commit/efeb8f344f5394a0e41d3940bad2b6a464ed0267))

## [14.20.0](https://github.com/ExaDev/agent-shim/compare/v14.19.2...v14.20.0) (2026-12-02)

### Features

* **rc:** verify the goal, compaction and turn verbs on Claude Code 2.1.330 2.1.331 2.1.332 2.1.333 2.1.334 ([2627fda](https://github.com/ExaDev/agent-shim/commit/2627fdab17a146bdcca7bf17fe9617b2dcf36786))

## [14.19.2](https://github.com/ExaDev/agent-shim/compare/v14.19.1...v14.19.2) (2026-12-02)

### Bug Fixes

* **launcher:** name the Remote Control session from --name ([dcfbe61](https://github.com/ExaDev/agent-shim/commit/dcfbe61442a005eb24141dae287832c2d86a55a0))

## [14.19.1](https://github.com/ExaDev/agent-shim/compare/v14.19.0...v14.19.1) (2026-12-02)

### Bug Fixes

* **deps:** override minimatch to a release that clears the audit advisories ([2ffde11](https://github.com/ExaDev/agent-shim/commit/2ffde11264120e0fcbda457a03c7c0aed71eb609))

## [14.19.0](https://github.com/ExaDev/agent-shim/compare/v14.18.0...v14.19.0) (2026-12-01)

### Features

* **frontdoor:** let the connect-path authorization rewrite hook return a promise ([241d213](https://github.com/ExaDev/agent-shim/commit/241d213886eac78f82127d997cc30966e1499d32)), references [#931](https://github.com/ExaDev/agent-shim/issues/931)

## [14.18.0](https://github.com/ExaDev/agent-shim/compare/v14.17.2...v14.18.0) (2026-12-01)

### Features

* **frontdoor:** add frontdoor start, the lazy-start path restart leaves out ([b655967](https://github.com/ExaDev/agent-shim/commit/b655967f94ae2c60a9b1d08332e15a4208e1a0ae))

## [14.17.2](https://github.com/ExaDev/agent-shim/compare/v14.17.1...v14.17.2) (2026-12-01)

### Bug Fixes

* **frontdoor:** send anthropic-version when fetching a lender's connector list ([6f356e0](https://github.com/ExaDev/agent-shim/commit/6f356e0f6cbe197e307190d14337dc1f13926484))

## [14.17.1](https://github.com/ExaDev/agent-shim/compare/v14.17.0...v14.17.1) (2026-12-01)

### Documentation

* confirm the real client publishes despite the REST route's 404 ([0a08a1b](https://github.com/ExaDev/agent-shim/commit/0a08a1bd321d62e2329891498034e133b105ccbf))
* state the Claude Code prerequisite, PATH note, and the missing contracts doc reference ([a563ad7](https://github.com/ExaDev/agent-shim/commit/a563ad7708ee3ed86c67cd737e66ecaac100aafd))

## [14.17.0](https://github.com/ExaDev/agent-shim/compare/v14.16.1...v14.17.0) (2026-12-01)

### Features

* **identity:** choose which granted lender serves a server-tool surface ([7f6d378](https://github.com/ExaDev/agent-shim/commit/7f6d3781ed77ac34bb52ea5aa130a22c04d101f5)), references [#929](https://github.com/ExaDev/agent-shim/issues/929) [#932](https://github.com/ExaDev/agent-shim/issues/932)

## [14.16.1](https://github.com/ExaDev/agent-shim/compare/v14.16.0...v14.16.1) (2026-12-01)

### Documentation

* record a live cross-login probe of connectors, artifacts and tools ([08491a2](https://github.com/ExaDev/agent-shim/commit/08491a2a48d6f0f497a3137e410f80e95d66f56b))
* record that a Remote Control session is scoped to its creator ([a66b5fc](https://github.com/ExaDev/agent-shim/commit/a66b5fc6ea25092b31ff12ad0353d4ce60442b73))
* record that auth status does not refresh an expired login ([5b6e670](https://github.com/ExaDev/agent-shim/commit/5b6e670f9a52281d3499cc92af5141ed81db7467))
* record that claude.ai accepts a door-originated worker's writes ([95bb953](https://github.com/ExaDev/agent-shim/commit/95bb953cf9283270184544189362596879657e2c))

## [14.16.0](https://github.com/ExaDev/agent-shim/compare/v14.15.0...v14.16.0) (2026-12-01)

### Features

* **frontdoor:** decide an artifact's owner across a borrower's grants ([8aa01a2](https://github.com/ExaDev/agent-shim/commit/8aa01a28df44ed89de6dd4b65696727e2859705b)), references [#932](https://github.com/ExaDev/agent-shim/issues/932) [#929](https://github.com/ExaDev/agent-shim/issues/929) [#931](https://github.com/ExaDev/agent-shim/issues/931)

## [14.15.0](https://github.com/ExaDev/agent-shim/compare/v14.14.0...v14.15.0) (2026-12-01)

### Features

* **frontdoor:** merge a borrower's connectors into GET /v1/mcp_servers ([c1f9c20](https://github.com/ExaDev/agent-shim/commit/c1f9c20bc9c036943c32beaa48ec0536475510da)), references [#929](https://github.com/ExaDev/agent-shim/issues/929) [#932](https://github.com/ExaDev/agent-shim/issues/932)
* **frontdoor:** swap a borrowed connector call's bearer at the door ([99047f9](https://github.com/ExaDev/agent-shim/commit/99047f9e3256fecccd7b5e49a7801474f1728e1f)), references [#929](https://github.com/ExaDev/agent-shim/issues/929) [#932](https://github.com/ExaDev/agent-shim/issues/932)
* **identity:** read a lender's stored claude.ai login for a borrowed request ([dc31aca](https://github.com/ExaDev/agent-shim/commit/dc31acad049ccfd9ef35347d9528b42d08a801aa)), references [#929](https://github.com/ExaDev/agent-shim/issues/929) [#932](https://github.com/ExaDev/agent-shim/issues/932)

### Bug Fixes

* **frontdoor:** keep a self-hosted launch off the connector-proxy host ([09fb4bd](https://github.com/ExaDev/agent-shim/commit/09fb4bd182d416a2b5926445dacaafb9fe9cda6b)), references [#929](https://github.com/ExaDev/agent-shim/issues/929) [#932](https://github.com/ExaDev/agent-shim/issues/932)

## [14.14.0](https://github.com/ExaDev/agent-shim/compare/v14.13.0...v14.14.0) (2026-12-01)

### Features

* **frontdoor:** name a session's Remote Control controllers ([c401d3e](https://github.com/ExaDev/agent-shim/commit/c401d3e77bed8caaf496e5649de35170db6631a7)), references [#932](https://github.com/ExaDev/agent-shim/issues/932) [#929](https://github.com/ExaDev/agent-shim/issues/929) [#930](https://github.com/ExaDev/agent-shim/issues/930)

## [14.13.0](https://github.com/ExaDev/agent-shim/compare/v14.12.5...v14.13.0) (2026-11-30)

### Features

* **identity:** let one identity grant another the use of its login ([fb8104c](https://github.com/ExaDev/agent-shim/commit/fb8104ccf69dc5a7967080719997bb2b25643204)), references [#929](https://github.com/ExaDev/agent-shim/issues/929)

### Documentation

* record a live cross-login probe of connectors and artifacts ([01260e0](https://github.com/ExaDev/agent-shim/commit/01260e0512e9b0bdd48f08a76654ec8e0908d3f0)), references [#930](https://github.com/ExaDev/agent-shim/issues/930) [#932](https://github.com/ExaDev/agent-shim/issues/932) [#929](https://github.com/ExaDev/agent-shim/issues/929)

## [14.12.5](https://github.com/ExaDev/agent-shim/compare/v14.12.4...v14.12.5) (2026-11-30)

### Bug Fixes

* **config:** classify the directories remote control server mode creates ([25e551a](https://github.com/ExaDev/agent-shim/commit/25e551a26341354752a63a054d2f6e26e1089216))

## [14.12.4](https://github.com/ExaDev/agent-shim/compare/v14.12.3...v14.12.4) (2026-11-30)

### Bug Fixes

* **launcher:** launch claude's unlisted subcommands without session options ([fa183c0](https://github.com/ExaDev/agent-shim/commit/fa183c0de4d61746ad106ff307b8f4325a80683f))
* **launcher:** match positional subcommands only where claude does ([154ff7a](https://github.com/ExaDev/agent-shim/commit/154ff7a41947081b243bd0ef558e899e95bd7c94))

## [14.12.3](https://github.com/ExaDev/agent-shim/compare/v14.12.2...v14.12.3) (2026-11-30)

### Bug Fixes

* **frontdoor:** serve self-hosted internal events in the shape claude reads ([0345c63](https://github.com/ExaDev/agent-shim/commit/0345c63fc47b49bb2228c44062855a1cfee650fe))

## [14.12.2](https://github.com/ExaDev/agent-shim/compare/v14.12.1...v14.12.2) (2026-11-28)

### Bug Fixes

* **config:** share output-styles between identities as a knowledge entry ([8ae5562](https://github.com/ExaDev/agent-shim/commit/8ae55627ae6d6170c2ba6aa5ffec4006a3c91edc)), references [#922](https://github.com/ExaDev/agent-shim/issues/922)

### Continuous Integration

* download install scripts to a file before running them ([a405fc8](https://github.com/ExaDev/agent-shim/commit/a405fc8d311186c775a32a0950e34cac7e322d50)), references [#920](https://github.com/ExaDev/agent-shim/issues/920)
* retry every network fetch in the workflow ([76e998f](https://github.com/ExaDev/agent-shim/commit/76e998f3a11047ef75ae73fafb7dee928e781ec7)), closes [#920](https://github.com/ExaDev/agent-shim/issues/920)

### Tests

* catch a download piped into a wrapped or pathed shell and report real line numbers ([72e1105](https://github.com/ExaDev/agent-shim/commit/72e1105d5c47a31e70dc087929bcf74d9d396ec6)), references [#920](https://github.com/ExaDev/agent-shim/issues/920)
* catch a download piped or substituted into any shell form, and not a file name ending in .sh ([83e4900](https://github.com/ExaDev/agent-shim/commit/83e4900c77dc1b6cbde851abfc686ddac86f1014)), references [#920](https://github.com/ExaDev/agent-shim/issues/920)

## [14.12.1](https://github.com/ExaDev/agent-shim/compare/v14.12.0...v14.12.1) (2026-11-26)

### Bug Fixes

* keep the shared process-table read from hanging or failing on one bad pid ([6aa01eb](https://github.com/ExaDev/agent-shim/commit/6aa01ebf0eeffff2cb3eb276e4a59b266c6950d0)), references [#918](https://github.com/ExaDev/agent-shim/issues/918)
* share one process-table read among concurrent running-process checks ([9a24bff](https://github.com/ExaDev/agent-shim/commit/9a24bff5c036fdf6859bacddedc1690e58275d70)), references [#918](https://github.com/ExaDev/agent-shim/issues/918)

### Tests

* name the unstartable ps catch in the transient-read guard and assert both callers answer ([f6f9d53](https://github.com/ExaDev/agent-shim/commit/f6f9d53302fb7c3f825a2b0ffb6be08381e07787)), references [#918](https://github.com/ExaDev/agent-shim/issues/918)

## [14.12.0](https://github.com/ExaDev/agent-shim/compare/v14.11.1...v14.12.0) (2026-11-23)

### Features

* **rc:** verify the goal, compaction and turn verbs on Claude Code 2.1.326 2.1.327 2.1.328 2.1.329 ([d73ee4e](https://github.com/ExaDev/agent-shim/commit/d73ee4ee0218f937177c1ef2265c9b7459d5df78))

## [14.11.1](https://github.com/ExaDev/agent-shim/compare/v14.11.0...v14.11.1) (2026-11-23)

### Documentation

* remove references to a private repository and a client ([f2db6bd](https://github.com/ExaDev/agent-shim/commit/f2db6bd6cc5e5dd52d8bdbed2885dc5514fc74c4))

### Tests

* account for the tests this change rewords and name the listing limit ([1288fb7](https://github.com/ExaDev/agent-shim/commit/1288fb7f5d8eb92ce7e397918000b20cfbce0fd5))
* bound both vitest calls of the suite listing and the deleted-test job from one budget ([7f5953c](https://github.com/ExaDev/agent-shim/commit/7f5953c9914311b3f67f97ba9945cfb02c4b3f73))
* count the cases of one test as one account when deleted tests are checked ([7493009](https://github.com/ExaDev/agent-shim/commit/7493009c79aef2049cf0e5cf5e00d8b519f6ec15))
* derive which pushes run the kept-tests guard from what the guard reads ([2dd6f84](https://github.com/ExaDev/agent-shim/commit/2dd6f8458b899d3fe3009ce3ffc178093f84f8e1))
* move the resolver's tests into the corpus as function cases ([625e50d](https://github.com/ExaDev/agent-shim/commit/625e50db85734859f7778a4da0ea1106022da9ca))

## [14.11.0](https://github.com/ExaDev/agent-shim/compare/v14.10.0...v14.11.0) (2026-11-14)

### Features

* **frontdoor:** route a model name auto/<selector>[/<class>] by what it names ([06b44ca](https://github.com/ExaDev/agent-shim/commit/06b44ca2ea94ae95be8c00d1da99dae4832d9503)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** send a selector's class on the Anthropic route as the id the session sent ([b100880](https://github.com/ExaDev/agent-shim/commit/b10088073663e1f1170b186cf535066c66b2cd5c)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **models:** reserve auto and auto/ names for virtual models ([a9639cb](https://github.com/ExaDev/agent-shim/commit/a9639cb65ffe0c04e2312cadbb896338e955768c)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **route:** add runtime route overrides per session, identity, provider and globally ([e1828d3](https://github.com/ExaDev/agent-shim/commit/e1828d309961d461ec3f016ec4e45712b9a4808d)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **route:** explain the override a Claude name meets, and list them in check ([442890b](https://github.com/ExaDev/agent-shim/commit/442890beb58f9a0c717d82adfd6c423a6bb88be6)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)

### Bug Fixes

* **catalogue:** clear a provider's running mark when its status write or refresh fails ([fa25c12](https://github.com/ExaDev/agent-shim/commit/fa25c1233f82dc0dea83f88c49d73df97d4d426e)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **doctor:** print the route overrides section in the text report ([d628091](https://github.com/ExaDev/agent-shim/commit/d6280916e34f3f5c97e1661cb03b490a927296f6)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **doctor:** report a file it cannot read as a finding, never stop the audit ([ce0bccc](https://github.com/ExaDev/agent-shim/commit/ce0bccc8b997219852698c21c0e03ba367547c6a)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **doctor:** report a provider-aliases.json it cannot use instead of stopping the audit ([af93ab1](https://github.com/ExaDev/agent-shim/commit/af93ab199316352bac7ec633267b2cfae5d6710b)), references [#837](https://github.com/ExaDev/agent-shim/issues/837) [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **doctor:** report a rename journal it cannot read instead of stopping the audit ([9231380](https://github.com/ExaDev/agent-shim/commit/9231380717d309758bfbe962b4ae9235e1a0aa25))
* **doctor:** report an unreadable claude-shim.json, and go on past an unreadable .claude.json ([3634478](https://github.com/ExaDev/agent-shim/commit/3634478c94535aca1d865cb3d17b85de2b18599a)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* drop a line the door's or headroom's log cannot write, where the log is written ([369ff25](https://github.com/ExaDev/agent-shim/commit/369ff254aabef8979c8f7cf69a4a7eb8d16d81d7)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* drop a log line that cannot be written inside a failure handler ([8a10751](https://github.com/ExaDev/agent-shim/commit/8a10751883467d80b3a41cd157a39d3f2643d5d9)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** answer a failed move request by what failed, with the relaunch ([f9a1133](https://github.com/ExaDev/agent-shim/commit/f9a11333d1b8229fb30de08a25e5b7c961b032c6)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** catch the supervisors' registry and configuration reads and go on ([41cc57a](https://github.com/ExaDev/agent-shim/commit/41cc57a31896f59c86398f5e0cd7247855cf8b29)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** drop a line an injected log throws on where the door and supervisors take it ([a4e8799](https://github.com/ExaDev/agent-shim/commit/a4e8799fb08b3b7c39bc12e4875c23dd79919f3e)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** expand no selector on a provider-scoped path ([66091cc](https://github.com/ExaDev/agent-shim/commit/66091ccfa49b7e0a48adf395fc78772d283fff7f)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** hold the CONNECT capture to dropping a record it cannot write ([6c8ee04](https://github.com/ExaDev/agent-shim/commit/6c8ee04e0fd2dd11f850b5394aeb9afd65e70247)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** keep a timer's loop ticking past a failed tick ([5d53d2c](https://github.com/ExaDev/agent-shim/commit/5d53d2c0fc6fec97e3f05d7aee73784bbce85058)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** let a context an override made lapse with the override ([20bd5ba](https://github.com/ExaDev/agent-shim/commit/20bd5ba9514b5451f97666030c6210fce35f6427)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** log a native sample's pruning that fails instead of throwing from its callback ([4e39d8a](https://github.com/ExaDev/agent-shim/commit/4e39d8aff49b41c19482d85c7dae0e033f38553b)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** log a start lock the watchdog cannot clear instead of failing its thread ([96a1720](https://github.com/ExaDev/agent-shim/commit/96a17201d5f896a8eda0bbd79e3a2968875a463f)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** log an admission refused for a registry read that failed for the moment ([4bd4d55](https://github.com/ExaDev/agent-shim/commit/4bd4d55d7c9704a6c56453cf725b33cac47c3317)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** log every boundary refusal and say what each comment's code does ([3392e54](https://github.com/ExaDev/agent-shim/commit/3392e54e0244cd3390e38ff989d197c155ed8f62)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** look identities up by the id a session carries, and rank pools from an injected home ([610b719](https://github.com/ExaDev/agent-shim/commit/610b71901cc06456028ad22e82ead86919166893)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** name a provider file's fault without its path in a refusal ([7859ec8](https://github.com/ExaDev/agent-shim/commit/7859ec8e1d59565d4d901b476ef5754710545bc0)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** name the fault without the path when a scoped provider's file is invalid ([e3808a8](https://github.com/ExaDev/agent-shim/commit/e3808a854f1e427d82395866e4491ac14463a5bc)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** never keep a read that failed for the moment as the file's fault ([d78c031](https://github.com/ExaDev/agent-shim/commit/d78c03119e1b1b51c0e4633b21956e62ecf15d61)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** pass a failure of the moment through the providers listing and stored catalogue ([20ff431](https://github.com/ExaDev/agent-shim/commit/20ff4315c44b1af0b7033dc9eeab18ba9f3b7fef)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** pass a failure of the moment through the targets, door state and route reads ([06775d5](https://github.com/ExaDev/agent-shim/commit/06775d52a1537beb69b0059e3c4cc5a039ddebeb)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** pass a registry read that failed for the moment through admission and lookups ([82a0078](https://github.com/ExaDev/agent-shim/commit/82a0078b5939ae44298233f8d504e665370285cd)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** read a scope's key only when the table has that scope ([7d15d38](https://github.com/ExaDev/agent-shim/commit/7d15d38b026942c7e45140a805049edc5648e67f)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** read an override's provider scope from the session's own route ([a7eaeb7](https://github.com/ExaDev/agent-shim/commit/a7eaeb705add0e76ca3cf6a260ac530bbf97a5cf)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** read the identity name only when an identity scope could decide the request ([4f65186](https://github.com/ExaDev/agent-shim/commit/4f651861354f1aa73abd8c399c44d270cf60b49b)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** refuse a renaming to the Anthropic route in a session launched on a provider ([4227326](https://github.com/ExaDev/agent-shim/commit/42273260dfc21c8e5b40073b0460aacbf4af6dce)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** refuse a request whose routing reads a local file it cannot use ([3e6c7d6](https://github.com/ExaDev/agent-shim/commit/3e6c7d6429a81989e19a255576390ef16accd9eb)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** refuse an override lookup whose identity.json cannot be read ([4cf415e](https://github.com/ExaDev/agent-shim/commit/4cf415e7c513718557cd1ab9a583cd2891ae88fe)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** remember the provider a session chose when an override moves it ([95be1a7](https://github.com/ExaDev/agent-shim/commit/95be1a75f29572a5e1e6ad7effdb03106a8d7763)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** say where a refused request's fault is, the request's or the door's ([54f3375](https://github.com/ExaDev/agent-shim/commit/54f3375aba2ed8f93b2adc6090311b2b4811d1d8)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** serve an account target on the session's own login on its own credential ([4397d37](https://github.com/ExaDev/agent-shim/commit/4397d37e15f7d68fd99d76fefff47d896a10210f)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** serve an acct: name on a chosen provider path as sent ([5f413e0](https://github.com/ExaDev/agent-shim/commit/5f413e07812c7c0dcac36236deb224781a292a8b)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** serve every provider-scoped path's model name as sent ([366d8dc](https://github.com/ExaDev/agent-shim/commit/366d8dc1f8e72e7eb206d07ba35b8d1258d10596)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** serve the own login on the Anthropic route beside a provider called anthropic ([c8808fd](https://github.com/ExaDev/agent-shim/commit/c8808fdc0a0a119027e8922788e8cf0c86084e8f)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** take a main-loop request's place in its launch's order when it arrives ([c2880e6](https://github.com/ExaDev/agent-shim/commit/c2880e6c46721f67e51737c164148c4dd9f0810a)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** treat a helper the door placed on a provider as the session's own request ([30a2807](https://github.com/ExaDev/agent-shim/commit/30a280716db91035560d50ffb5c47cc2def50229)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **headroom:** keep the routing setting last read through a failure of the moment ([340a183](https://github.com/ExaDev/agent-shim/commit/340a183e9db5e188761817be87dccbc48c816fe3)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **models:** answer a selector whose state cannot be read with a refusal, not a throw ([ea35adf](https://github.com/ExaDev/agent-shim/commit/ea35adf27e9faaa2a831feff4a63546ff9dcf0a1)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **models:** look records up by a chosen name through their own keys only ([66cc0a9](https://github.com/ExaDev/agent-shim/commit/66cc0a936a4eaa5e1f459f66ccc2d3cdd2393499)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **models:** offer anthropic/<model> in a refusal only while that name reaches Anthropic ([7c21d4e](https://github.com/ExaDev/agent-shim/commit/7c21d4e27089b7fc6b7b5ce24c129d5e7c993904)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* read every string-keyed record by its own keys, held by type across src ([1589116](https://github.com/ExaDev/agent-shim/commit/15891163ea25383831b2fcb912d59df47dd0b6b9)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **route:** check an override's target with the door's own selector expansion ([0ad7072](https://github.com/ExaDev/agent-shim/commit/0ad70727596584d35c6546f71aff0279fd5d4314)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **route:** match an override's key in any case, and store it in lower case ([4e807f0](https://github.com/ExaDev/agent-shim/commit/4e807f0ccc8520fea414e128934bcb41c372f012)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **route:** name a removed override by the key as it was stored ([9cc3738](https://github.com/ExaDev/agent-shim/commit/9cc37383a22a5d7fd906941c0584c4e24a493654)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **route:** never write a route overrides file the readers refuse ([f2a7cd2](https://github.com/ExaDev/agent-shim/commit/f2a7cd2cba4187a95170fd277d5858fe27f18ee0)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **route:** report a removal's stored keys as a list ([c69d64c](https://github.com/ExaDev/agent-shim/commit/c69d64cb16b6bc08606b146a85721a4fa2d5b718)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **route:** report the stored key when an override is removed too ([25ebe22](https://github.com/ExaDev/agent-shim/commit/25ebe2267ce85cb9cba1b30be29483202880e6f7)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)

### Code Refactoring

* classify a read failure as the file's own in one place ([f299068](https://github.com/ExaDev/agent-shim/commit/f299068f40e128bb730719b1449fc52fb3364a5c)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** share the provider reads the resolver keeps by revision ([ba093f0](https://github.com/ExaDev/agent-shim/commit/ba093f039bd6e85ac22e25860247a575bc341426)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **route:** name the override removal route remove, confirmed as every removal is ([f3e467a](https://github.com/ExaDev/agent-shim/commit/f3e467acb4f432579fa4a4d920d54be45fbdacd7)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)

### Documentation

* **route:** say exactly what overrides and selectors refuse and report ([3c7d2bb](https://github.com/ExaDev/agent-shim/commit/3c7d2bbe6b519ea93d0a165cdbc5d6ff337dccd1)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **route:** say how the selector ranks a pool, and drop counts from the body-reading docs ([fe9e48d](https://github.com/ExaDev/agent-shim/commit/fe9e48d925d882e918fa9d9413a70d7321d530d6)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* say an override-moved session scopes and lapses to the route it chose ([2c2cf10](https://github.com/ExaDev/agent-shim/commit/2c2cf10b705d0562a8912cee4a8941c500ab6cb2)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* say the client's path choice is read from the request as received, and state the allowances ([4eebb1e](https://github.com/ExaDev/agent-shim/commit/4eebb1e8a9d328ae46776182070c55d61346a4f1)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* say what the providers listing, guardedNameRead and the timer guard hold ([b8486e7](https://github.com/ExaDev/agent-shim/commit/b8486e7f711f2c9defc844692dfb6f2df8643226)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* say what the request-body and route-command texts describe ([c00e105](https://github.com/ExaDev/agent-shim/commit/c00e105205f21e77a50c219615d29aaf5f273881))
* say what the tests, the provider-launch refusal and doctor's limit are ([834ce17](https://github.com/ExaDev/agent-shim/commit/834ce17b3c3bfb07a99d4c64396a65c9f55d0662)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* say which appends go through appendLogText and what it reports of a dropped line ([d2b89c9](https://github.com/ExaDev/agent-shim/commit/d2b89c91c2f7723bcc816daf6ecd28376d5c94f1)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* say which refusals ask for a retry and which timers a source test holds ([5beff23](https://github.com/ExaDev/agent-shim/commit/5beff2363a4624dd130fb9f47abaaba4e7193ed2)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* state the route commands' output and the door's answers for a local file it cannot use ([3ac5743](https://github.com/ExaDev/agent-shim/commit/3ac5743e2ca20f56a4e9a9a4c5934a854b40421b)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* state the source guards' scope and what the injected-log tests assert ([998c79c](https://github.com/ExaDev/agent-shim/commit/998c79cb988a3931dac76553e419c23d03ec62dd)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* state what the door answers and what the supervisors' loops catch as the code does ([a9d0cb0](https://github.com/ExaDev/agent-shim/commit/a9d0cb0e1c199057f8b7d272cefbd05592c19ad3)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* state what the provider listing throws and what the route commands print as JSON ([9561005](https://github.com/ExaDev/agent-shim/commit/9561005f4ea01b15ec9222b94cd40b52ccfdbc06)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* state what the supervisors' tries cover, whose path a provider path is, and the new tests ([d0a60a9](https://github.com/ExaDev/agent-shim/commit/d0a60a9fd0d1140e90624d7614591254584a3e36)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)

### Continuous Integration

* check the Rust workspace, the dependency allowlist and the corpus in Required checks ([1cbc4ab](https://github.com/ExaDev/agent-shim/commit/1cbc4abe280cd8da65b0b9f5c88415b7b45ee79a))
* fail a pull request that deletes a test no case or dropped row accounts for ([48ab176](https://github.com/ExaDev/agent-shim/commit/48ab176811e32ee3f4cc7fc5f22c0a8d58d99346))
* report a title that changes between runs as unstable and not as a deletion ([1ee6992](https://github.com/ExaDev/agent-shim/commit/1ee6992f270c16136a77ff37a90ca05fa377a6cb))
* run the deleted-test check on both platforms the suite runs on ([c77a730](https://github.com/ExaDev/agent-shim/commit/c77a730009f8ff25146fccde70886c159c0e61a2))

### Tests

* ask a fake Keychain in the command-line tests, and say why a command failed ([378ea3f](https://github.com/ExaDev/agent-shim/commit/378ea3f8fe3e1dc3a143b97dad36fc6bf82f0f12)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* derive the file-fault guard's codes from the set it holds src to ([9ab2e8b](https://github.com/ExaDev/agent-shim/commit/9ab2e8b549ff9ed20ca8b3bf6e608a758f8c49d6)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* derive the guard's listing time from the number of test files ([31e8943](https://github.com/ExaDev/agent-shim/commit/31e89439414745cafccc5d566e7c24d4cad54e71))
* fail the completeness check when a case is skipped, dropped or does nothing ([7b18436](https://github.com/ExaDev/agent-shim/commit/7b18436ffb742aae6bfed06ed9ac46321cbbac94))
* fix the corpus key order, number and escape rules and the recorded helper cases ([4f9d973](https://github.com/ExaDev/agent-shim/commit/4f9d973fb4c12950c52f49b03eccbe2acc17527d))
* **frontdoor:** cover the move request a helper's account selector leaves in a supervised session ([8a0dab9](https://github.com/ExaDev/agent-shim/commit/8a0dab9376216754fe123e782ef6512bf7af8c6d))
* **frontdoor:** drive each routing behaviour the configuration model states ([da3f13f](https://github.com/ExaDev/agent-shim/commit/da3f13f963087219bba91394fae82106638272a9)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** hold the boundary to logging each refusal it answers ([6dfb457](https://github.com/ExaDev/agent-shim/commit/6dfb457c0185eff0df9fa22e645263690b8298b9)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** hold the capture file to its owner-only mode ([fa41dca](https://github.com/ExaDev/agent-shim/commit/fa41dcad189816f43f7bf8fe0d9359d43be1aeb4)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **frontdoor:** hold the override mark while a moved session asks for auto ([eb18f98](https://github.com/ExaDev/agent-shim/commit/eb18f983daa3ab0f534b4aa304bba1e3b60c9c5c))
* **frontdoor:** refuse each kind of local file fault the boundary names ([276b717](https://github.com/ExaDev/agent-shim/commit/276b71795114bea0440e634fd68877b7d6255cd1)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* give each deleted test its own account and ignore a case the TypeScript runner skips ([63cd27b](https://github.com/ExaDev/agent-shim/commit/63cd27bfd3e18fc999346d9d15986f3e3c9cfeb8))
* give two supervisor tests titles that do not change between runs ([d95a508](https://github.com/ExaDev/agent-shim/commit/d95a508e14a1280941257f40268d6e65cbb655b6))
* hold the routing setting's read fallback and the move refusal's relaunch hint ([990a72b](https://github.com/ExaDev/agent-shim/commit/990a72bd2d693e608a341a94877759b9fcbaf31d)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* keep a table of the tests that stay and guard it against the suite's listing ([3b150e3](https://github.com/ExaDev/agent-shim/commit/3b150e3b297ae9cbef51e4f577dc5323e4606a36))
* let the source guards pass over a module removed while they read ([f3e9d93](https://github.com/ExaDev/agent-shim/commit/f3e9d939dc7f6143b3c54fcb3526841320398532)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* list the route overrides file in the layout conformance case ([9879e68](https://github.com/ExaDev/agent-shim/commit/9879e6847829d332922273293d8c8803bfc6c8b5)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **models:** hold the model targets' transient reads through the real port ([982fcd8](https://github.com/ExaDev/agent-shim/commit/982fcd8088cf1a77ebd05af19e69e8dea390d2d6)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* move the pure helpers' tests into a language-neutral conformance corpus ([3acb42a](https://github.com/ExaDev/agent-shim/commit/3acb42a013906f16a363349c035ee62bf9ac51c6))
* name the modules each timer guard check reads ([41b6370](https://github.com/ExaDev/agent-shim/commit/41b63704b765b86604f191617b50d30f675cabac)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* name the tests that read the repository's own files *.repo.test.ts ([c3279cb](https://github.com/ExaDev/agent-shim/commit/c3279cb81715d4a35f74f2ccc1f604dc5875dc27)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* prove the corpus scrub check on every id prefix, a cookie in JSON and the address boundaries ([98feb00](https://github.com/ExaDev/agent-shim/commit/98feb00b2504c9bf371d3f96c33ad7849480ebf7))
* read one set of source modules in the three source guards ([4f9d040](https://github.com/ExaDev/agent-shim/commit/4f9d040f96404792f6badf0b3efeeef259814329)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* record the tilde, rule path, ancestor and shell quoting helpers in the corpus ([d745b16](https://github.com/ExaDev/agent-shim/commit/d745b16e599c26baf0c36b849f25c721ebfba3b3))
* **route:** cover the edges of overrides, selectors and explain ([6b46d34](https://github.com/ExaDev/agent-shim/commit/6b46d34cf096f0e231a4203c1c6c6df74e0af677)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **route:** cover the override and selector paths the docs describe ([9b58a98](https://github.com/ExaDev/agent-shim/commit/9b58a98bd1504da8ef4c967081196d0df048f9ce)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* **route:** hold route list to its order by scope label and by key ([a563294](https://github.com/ExaDev/agent-shim/commit/a5632947bfbdc70607963d0a01f3e5438197ceb7)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* run the command-line harness as on macOS on every host, against the fake Keychain ([86b7428](https://github.com/ExaDev/agent-shim/commit/86b7428e36a959f93f7c6d352f1e118b051c6b70)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* say what the handler-log guard reads ([36e4271](https://github.com/ExaDev/agent-shim/commit/36e42714b8bcf021ffe9af7e1ef36630a836df75)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* say what the reader and waiting-loop guards read ([76b2b85](https://github.com/ExaDev/agent-shim/commit/76b2b85f98866f16358e7c598e4797d51a6087a3)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* say which calls the capture and log tests fail and what the append guard reads ([4399c79](https://github.com/ExaDev/agent-shim/commit/4399c795286896dac8ae5ef9b776d0d6d5f8e0da)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* scan every encoding of corpus content and bind each exception to its value ([7cc4dca](https://github.com/ExaDev/agent-shim/commit/7cc4dca1e053f170c7f9d66fd9e56313b8db31ed))
* scan the raw text, message fragments and percent-encoding, and cover more credential classes ([dfe4652](https://github.com/ExaDev/agent-shim/commit/dfe4652c44c42a3506b76b45777ead07c561ed14))
* send the credential cache's Keychain store in the command-line tests to the fake ([47a9fb3](https://github.com/ExaDev/agent-shim/commit/47a9fb3d7a35cdda371cb992bab4e41618526bc4)), references [#755](https://github.com/ExaDev/agent-shim/issues/755)
* split the conformance call table into one module per area ([b31298f](https://github.com/ExaDev/agent-shim/commit/b31298f342e1f42665335ca812905b5daf036961))
* state what the deleted-test check proves and which titles are unstable ([4821bf7](https://github.com/ExaDev/agent-shim/commit/4821bf707a0e48f1ec9ac2fcc90d12349ad07584))

## [14.10.0](https://github.com/ExaDev/agent-shim/compare/v14.9.0...v14.10.0) (2026-11-14)

### Features

* **rc:** run the verbs on an unverified patch release of a verified minor, with a warning ([b98f887](https://github.com/ExaDev/agent-shim/commit/b98f8878931cb30f88ecf211d9f962e0c45242ed))

### Bug Fixes

* **ci:** turn the git hooks off for the release commit and its push ([7232e45](https://github.com/ExaDev/agent-shim/commit/7232e456ccb60f56eb9187ddbd693dfe1c102a28)), references [#531](https://github.com/ExaDev/agent-shim/issues/531)

### Continuous Integration

* merge the daily Claude Code versions pull request once its dispatched CI passes ([0c41738](https://github.com/ExaDev/agent-shim/commit/0c41738ec19e3783b1011e37e6577afa288f5d2a))

## [14.9.0](https://github.com/ExaDev/agent-shim/compare/v14.8.0...v14.9.0) (2026-11-14)

### Features

* **ci:** install a homebrew/core formula through the shared brew-install step ([dd7247e](https://github.com/ExaDev/agent-shim/commit/dd7247e11d0ef0a90e356d6e89d1ea8fec86e93b))
* **ci:** verify each Claude Code release on macOS as well as Linux ([fd923e3](https://github.com/ExaDev/agent-shim/commit/fd923e36cd4141b461c024f4950fafb8a432ba50))

### Bug Fixes

* **test:** count a test that runs a repository file as a child process as one that reads the repository ([3efa3e3](https://github.com/ExaDev/agent-shim/commit/3efa3e342e8c487a5be0c6f516d30021f9a1a038))

## [14.8.0](https://github.com/ExaDev/agent-shim/compare/v14.7.1...v14.8.0) (2026-11-14)

### Features

* **scripts:** let the lab run a given Claude Code binary and agent-shim bundle ([11613a7](https://github.com/ExaDev/agent-shim/commit/11613a7dca77552e0f4a43e63a2e26ad1c08960c))
* **scripts:** verify a Claude Code release with one command ([6dd205b](https://github.com/ExaDev/agent-shim/commit/6dd205b8ad84533e7771b51e52a53cb44e8deffb))

### Continuous Integration

* verify each new Claude Code release on a schedule ([2504edf](https://github.com/ExaDev/agent-shim/commit/2504edf6589f0aee158816a49f4f63c5716ce288))

## [14.7.1](https://github.com/ExaDev/agent-shim/compare/v14.7.0...v14.7.1) (2026-11-14)

### Bug Fixes

* **turbo:** key the test cache on every tracked file ([1261232](https://github.com/ExaDev/agent-shim/commit/1261232538a5960b31835510dcec5df857a09216))

### Tests

* run every test that reads the repository's files on each push ([a22f60e](https://github.com/ExaDev/agent-shim/commit/a22f60eb5209b13a235e8910e31952c055bd4177))

## [14.7.0](https://github.com/ExaDev/agent-shim/compare/v14.6.1...v14.7.0) (2026-11-14)

### Features

* **frontdoor:** gate a fresh self-hosted session on the version its launch recorded ([3877d1b](https://github.com/ExaDev/agent-shim/commit/3877d1b598cb45ba9b31d0dab2972142c011794f)), closes [#824](https://github.com/ExaDev/agent-shim/issues/824)

## [14.6.1](https://github.com/ExaDev/agent-shim/compare/v14.6.0...v14.6.1) (2026-11-14)

### Bug Fixes

* **frontdoor:** answer a refused Remote Control verb with the status of whose fault it is ([8fdfbf6](https://github.com/ExaDev/agent-shim/commit/8fdfbf6cc42c809421b8fe28155978cedf08f6eb)), references [#823](https://github.com/ExaDev/agent-shim/issues/823)
* **frontdoor:** answer a refused Remote Control write with the status of whose fault it is ([eb7cd0b](https://github.com/ExaDev/agent-shim/commit/eb7cd0b7bbf427e3c13391c3fc4e5519f0f9529f)), references [#823](https://github.com/ExaDev/agent-shim/issues/823)

## [14.6.0](https://github.com/ExaDev/agent-shim/compare/v14.5.1...v14.6.0) (2026-11-14)

### Features

* **scripts:** add an isolated self-hosted Remote Control lab ([f4910f3](https://github.com/ExaDev/agent-shim/commit/f4910f322e085f4f04898337a4cfb8d332f83562))
* **scripts:** bring the lab up on each Remote Control route, with nothing of it in shared state ([4233d45](https://github.com/ExaDev/agent-shim/commit/4233d45bfb2e86da1495b337ecf4e85e61270616))
* **scripts:** give the lab its own HOME and catch git's own egress ([8beb7fe](https://github.com/ExaDev/agent-shim/commit/8beb7fe94bd0a2f9ce7fb92528c19afb0e39882b))
* **scripts:** pin the lab's CLI, check its sockets and stop it by pid ([fe641f2](https://github.com/ExaDev/agent-shim/commit/fe641f25ec0f7976ef5b5bd141de53d1d181ed5c))

### Bug Fixes

* **frontdoor:** attribute a launch by the configuration directory its child runs with ([be909ed](https://github.com/ExaDev/agent-shim/commit/be909ed5e3f65224257db1f384b70fde9a1eac34))
* **frontdoor:** attribute redirected connections by their peer, and tap native sessions ([99a0d17](https://github.com/ExaDev/agent-shim/commit/99a0d17b586393ddc777894f6fc8c6efd2159cda))
* **frontdoor:** decide the self-hosted mode by the launch, not the request ([09cbcc3](https://github.com/ExaDev/agent-shim/commit/09cbcc3c8ee8380b67f383a95a82d753f16c854a))
* **frontdoor:** end sessions decided under a mint that no longer holds ([a4e7903](https://github.com/ExaDev/agent-shim/commit/a4e7903ab51de99775cb331b9699dfe2c3619e1c))
* **frontdoor:** forward nothing a self-hosted Remote Control session sends ([ad7d084](https://github.com/ExaDev/agent-shim/commit/ad7d084630f18bf97eac0ce4597a01afacb4a6c9)), closes [#731](https://github.com/ExaDev/agent-shim/issues/731)
* **frontdoor:** give the self-hosted profile answer the email the client requires ([54d14d2](https://github.com/ExaDev/agent-shim/commit/54d14d2df0b4420fa52dde2baf43d6751d37c197))
* **frontdoor:** never route or forward a self-hosted session's request to the real API ([2410a98](https://github.com/ExaDev/agent-shim/commit/2410a982714164b24c5560cb3c18e09b249eb3f9))
* **frontdoor:** read a peer's lsof endpoint with the dial authority parser ([0fc2e14](https://github.com/ExaDev/agent-shim/commit/0fc2e14c7952be8060840b808a52514d878d89a2))
* **frontdoor:** read a terminated session's request target one way ([bbee000](https://github.com/ExaDev/agent-shim/commit/bbee0008b497c6bb713cfe666c0e7f1d5c3a353f))
* **frontdoor:** recognise the minted identity's launch by its id ([12dd446](https://github.com/ExaDev/agent-shim/commit/12dd446aba09649fe1116a525ae9c6ec46350999))
* **frontdoor:** record the identity of a mint made before ids were recorded ([1d9d22a](https://github.com/ExaDev/agent-shim/commit/1d9d22a2d0e2829c7748a4ef46d0f9f8f0c9c472))
* **frontdoor:** record the routed pass-through at dispatch, headroom hop included ([6781740](https://github.com/ExaDev/agent-shim/commit/67817400d7c92d8dadea72d2ec5a878af8bdc73e))
* **frontdoor:** record the routed pass-through to the real API in the capture ([65a2a73](https://github.com/ExaDev/agent-shim/commit/65a2a73aa53e8e5a15ec69420b77bf74762d44f9))
* **frontdoor:** refuse a request path a base-resolving reader would read as another ([09a0bb8](https://github.com/ExaDev/agent-shim/commit/09a0bb8b6951d8412dc402c6d25082567ca61d71))
* **frontdoor:** refuse a request target the URL parser cannot read ([739286e](https://github.com/ExaDev/agent-shim/commit/739286e61d62e7da604f9c47be5181abf32c5d8d))
* **frontdoor:** refuse a self-hosted session's blind tunnels ([e75eebd](https://github.com/ExaDev/agent-shim/commit/e75eebdf59873a3839497208ee46f3b4c5db0cf0))
* **frontdoor:** treat a capability with no registry entry as the self-hosted mode's ([911aac4](https://github.com/ExaDev/agent-shim/commit/911aac4c4711824d67e0eccbf10c7e5b97d066c6))
* **scripts:** count the routed pass-through as a lab leak and fail an empty capture ([33f824a](https://github.com/ExaDev/agent-shim/commit/33f824aa092673ffb55d19f759e0ef14a646dfa8))
* **scripts:** keep the CLI's own ssh probe of GitHub from leaving the lab ([3dfdf55](https://github.com/ExaDev/agent-shim/commit/3dfdf55e3396f9e8414ffecbfa6b2058dc8328a7))
* **scripts:** take the lab's ports from closedLoopbackPort ([1ae2ba6](https://github.com/ExaDev/agent-shim/commit/1ae2ba63c4fd7b383c26961af061d90484aea740))

### Code Refactoring

* **frontdoor:** move the self-hosted mode's real wiring out of the door's command file ([9189214](https://github.com/ExaDev/agent-shim/commit/9189214b397c51ba17667d8726368e2240adc890))

### Documentation

* describe how the self-hosted mode attributes launches and what it forwards ([d5c9c7f](https://github.com/ExaDev/agent-shim/commit/d5c9c7f4fb2bfa3d2ee7b7d0f34dd079e6971839))
* state the self-hosted answers' contract rather than one run's counts ([0a51e26](https://github.com/ExaDev/agent-shim/commit/0a51e260c8d658461444e520c306b3ed986cd677))

### Tests

* **frontdoor:** count the self-hosted refusal's echo of the request path ([0cc07e5](https://github.com/ExaDev/agent-shim/commit/0cc07e5c91ca1b6be72a2e98f209cafa550b2864))
* **frontdoor:** drive the self-hosted isolation cases through both ways traffic arrives ([283849f](https://github.com/ExaDev/agent-shim/commit/283849f390c7e6c9caa8180c2fcd7550cd493e0b))
* **frontdoor:** give each self-hosted resolution a request of its own ([30a2d6f](https://github.com/ExaDev/agent-shim/commit/30a2d6fed835867d715a6c9505ac8fb5a73d58df))

## [14.5.1](https://github.com/ExaDev/agent-shim/compare/v14.5.0...v14.5.1) (2026-11-14)

### Documentation

* give the typed API's REST routes with the prefix the door serves them under ([70f7ab7](https://github.com/ExaDev/agent-shim/commit/70f7ab754805186aa75c65033138955dcc95671b)), references [#823](https://github.com/ExaDev/agent-shim/issues/823)

## [14.5.0](https://github.com/ExaDev/agent-shim/compare/v14.4.0...v14.5.0) (2026-11-13)

### Features

* **frontdoor:** put a person's typed turn into a Remote Control session ([99a7758](https://github.com/ExaDev/agent-shim/commit/99a775866000152edfbe54a1bb7afd97097181a1))
* **frontdoor:** verify the session verbs on Claude Code 2.1.325 ([d28eac7](https://github.com/ExaDev/agent-shim/commit/d28eac78c5c4241a79c4b390be6bc0260ca3e722))
* **launcher:** load the control plugin into every unsupervised session launch ([f4c628d](https://github.com/ExaDev/agent-shim/commit/f4c628d51ff5df8404eae445cd8e822beda853b3)), closes [#803](https://github.com/ExaDev/agent-shim/issues/803)

### Bug Fixes

* **frontdoor:** confirm a self-hosted turn by the origin the worker stamps ([05a1829](https://github.com/ExaDev/agent-shim/commit/05a1829dc8b3fbcca8d90e1c1940cc196e370fdb))

### Documentation

* **frontdoor:** say when a worker first reports its version ([1984c48](https://github.com/ExaDev/agent-shim/commit/1984c485413fe6177fbfb6adba39aeed5e9bf485))
* record the launched route as run against live sessions ([b244899](https://github.com/ExaDev/agent-shim/commit/b244899c8c21afbe21abd3a81911940e4909c142))
* record the launched route on 2.1.325 and the launches that load nothing ([f843805](https://github.com/ExaDev/agent-shim/commit/f843805b9655a56a5cd84558b31d1de82c25611e))

## [14.4.0](https://github.com/ExaDev/agent-shim/compare/v14.3.2...v14.4.0) (2026-11-13)

### Features

* **doctor:** report farm links that lead nowhere, and resync a farm without launching ([1c55b2e](https://github.com/ExaDev/agent-shim/commit/1c55b2e06e93f259cb1dbf460436c8e00201b1d0))

### Bug Fixes

* **doctor:** print the legacy-name and models findings in the text report ([0dbffe7](https://github.com/ExaDev/agent-shim/commit/0dbffe7bd8b2f35f8377d05e8437f9199ac838a3))

### Code Refactoring

* **doctor:** move the text report into its own module ([d0326d6](https://github.com/ExaDev/agent-shim/commit/d0326d62c4633526a6b737a12ca44127d1c72af8))

## [14.3.2](https://github.com/ExaDev/agent-shim/compare/v14.3.1...v14.3.2) (2026-11-13)

### Bug Fixes

* **farm:** leave out a shared entry whose symlink in ~/.claude leads nowhere ([31827da](https://github.com/ExaDev/agent-shim/commit/31827dadea85a2f7c1f3ef4f5c80dc4d98c1abf2)), closes [#815](https://github.com/ExaDev/agent-shim/issues/815)

## [14.3.1](https://github.com/ExaDev/agent-shim/compare/v14.3.0...v14.3.1) (2026-11-13)

### Bug Fixes

* **frontdoor:** say that rc send arrives as another session's message ([1ec3a28](https://github.com/ExaDev/agent-shim/commit/1ec3a289f87f8d5d8210b34b25f0c9414ee4f162))

## [14.3.0](https://github.com/ExaDev/agent-shim/compare/v14.2.4...v14.3.0) (2026-11-13)

### Features

* **frontdoor:** drop a provider's server tools by cutting their spans out of the request ([1122dd0](https://github.com/ExaDev/agent-shim/commit/1122dd0c21198c793bf3624d2785cf64c9acf3c9))
* **frontdoor:** follow a provider's served model with the model auto ([ea1caf4](https://github.com/ExaDev/agent-shim/commit/ea1caf4da3959ffb2ca7c347d32550b30bae0add))
* **frontdoor:** select a provider by its bare name and keep bare model names out of provider names ([904a1e7](https://github.com/ExaDev/agent-shim/commit/904a1e7d4b45d150aa6fe4c28541c494d6f87843))
* **provider:** add a per-provider server-tools setting ([1df3330](https://github.com/ExaDev/agent-shim/commit/1df3330fe6f4be748999e191c51ee5b1a88ae8fb))

### Bug Fixes

* **catalogue:** bound a model-list read, never follow a redirect and strip a byte order mark ([8386dd0](https://github.com/ExaDev/agent-shim/commit/8386dd0316a4b0ccf833bbbfd14f243889a479c2))
* end a remembered window when the clock has stepped back behind its stamp ([d5ec656](https://github.com/ExaDev/agent-shim/commit/d5ec65679a29f88b32e18dc22f16579db3990b8b))

### Tests

* hold a refused-connect port outside the range the system assigns ([60a9d68](https://github.com/ExaDev/agent-shim/commit/60a9d68982632d2e8f9dede6fa5b65a66e328ec3))

## [14.2.4](https://github.com/ExaDev/agent-shim/compare/v14.2.3...v14.2.4) (2026-11-13)

### Bug Fixes

* resolve hono at or above the patched release ([c8d36a7](https://github.com/ExaDev/agent-shim/commit/c8d36a7700793fd2d6998f8c6fdf12d40fda0914)), references [#796](https://github.com/ExaDev/agent-shim/issues/796)

## [14.2.3](https://github.com/ExaDev/agent-shim/compare/v14.2.2...v14.2.3) (2026-11-13)

### Bug Fixes

* resolve @hono/node-server at or above the patched release ([f6d9f95](https://github.com/ExaDev/agent-shim/commit/f6d9f9568ad3375a36bd897a5ed18ecb20be337f)), references [#793](https://github.com/ExaDev/agent-shim/issues/793)

## [14.2.2](https://github.com/ExaDev/agent-shim/compare/v14.2.1...v14.2.2) (2026-11-11)

### Bug Fixes

* recognise a launcher wrapper by reading it, never running it ([955699c](https://github.com/ExaDev/agent-shim/commit/955699c3be9d1ce67c7b62046fa034ee847d32d6))
* recognise a wrapper that execs the launcher through a resolved variable ([3a3c3df](https://github.com/ExaDev/agent-shim/commit/3a3c3dfc62f669bda1be53d3de9019f1a9200cb8))
* skip a PATH claude whose launch ends in agent-shim ([29e82c0](https://github.com/ExaDev/agent-shim/commit/29e82c08190a7938921fab6f635853d81d1e1f13))

## [14.2.1](https://github.com/ExaDev/agent-shim/compare/v14.2.0...v14.2.1) (2026-11-11)

### Bug Fixes

* end a launch with the identity-creating command when the picker has nothing to offer ([5ec361f](https://github.com/ExaDev/agent-shim/commit/5ec361fd2c9a60926d69e511e71072b559c4194b))

## [14.2.0](https://github.com/ExaDev/agent-shim/compare/v14.1.0...v14.2.0) (2026-11-10)

### Features

* **frontdoor:** route a session by the context its main loop is on, bare model names included ([915da6a](https://github.com/ExaDev/agent-shim/commit/915da6ab2dfbd749d8c1f9130fef45312394472e))

### Bug Fixes

* **frontdoor:** keep the route file as every door reads it and put the facts beside it ([dbd596d](https://github.com/ExaDev/agent-shim/commit/dbd596daacaf5d812cc9b5ea9adfdcf56a74ed3a))
* **frontdoor:** read and rewrite the top-level model field, not the first model in the head ([aabdb5e](https://github.com/ExaDev/agent-shim/commit/aabdb5e047a440c997422095bc9d56b3a0d5086a))
* **frontdoor:** serve a request that chose no route by the context's provider, whatever it names ([a6c837b](https://github.com/ExaDev/agent-shim/commit/a6c837b5375107e37929683efca68ac6bb94ef68))

### Documentation

* describe the route context and how a bare Claude model name follows it ([d170f3b](https://github.com/ExaDev/agent-shim/commit/d170f3bcef2e56f48b238a61220dcc6cf6b64217))
* name the route context section for what it covers, and describe the two files ([dc48817](https://github.com/ExaDev/agent-shim/commit/dc48817314caa5975cd0b350158e8b8d25a7ecd8))
* say what a door that predates the context file leaves behind ([f9d8964](https://github.com/ExaDev/agent-shim/commit/f9d89640cca1d13d6f217a9d971957bcfa5f43b5))
* say what a request that chose no route gets, and what a Claude name and the model field are ([539e487](https://github.com/ExaDev/agent-shim/commit/539e487999af6006a425f73db02223f5b937fcbc))

### Tests

* **frontdoor:** pin the credential name in a change, the reader bound and the route file version ([c7d1d4d](https://github.com/ExaDev/agent-shim/commit/c7d1d4d77a20c61dfad750aa41e358920f0af713))
* **frontdoor:** pin the way back as written, no credential value, and the antigravity mapping ([bb86b6a](https://github.com/ExaDev/agent-shim/commit/bb86b6a091a88814f6912a912717d9f57d55e359))
* keep fakeFs a copy of the files it is given, and edit a provider file through its own helper ([16f1565](https://github.com/ExaDev/agent-shim/commit/16f1565ba58d5a286a9ee72f34f74ce9babea4df))

## [14.1.0](https://github.com/ExaDev/agent-shim/compare/v14.0.4...v14.1.0) (2026-11-10)

### Features

* **frontdoor:** answer whether a live launch carries a session id ([bba9da2](https://github.com/ExaDev/agent-shim/commit/bba9da28fa62a3dcf0f280c1b301d229129d5064))
* **frontdoor:** follow the main loop's provider for a subagent that carries only an agent id ([fb011cd](https://github.com/ExaDev/agent-shim/commit/fb011cdb6f7c4ce457fdb4a6b5f8f602b5652432))
* **frontdoor:** keep a launch's main-loop route across a door restart ([52c185f](https://github.com/ExaDev/agent-shim/commit/52c185f24e5b734f923931a56708901bb7177f6e))
* **launcher:** ask door-routed children for Claude Code's request class ([a9fe5d7](https://github.com/ExaDev/agent-shim/commit/a9fe5d7e2741ba12d9874f09fa0673d2d0aca31f))

### Bug Fixes

* **frontdoor:** decode a scanned body whole across chunk boundaries ([7b461df](https://github.com/ExaDev/agent-shim/commit/7b461dfa8de13b5d25b01d4a8e02ac0193700af4))
* **frontdoor:** drop the duplicate product prefix from the route store failure line ([02c8f68](https://github.com/ExaDev/agent-shim/commit/02c8f68a09fac9f323b292389aacc70038e061a0))
* **frontdoor:** fail a scan of a request body that was already read to its end ([1b95b3d](https://github.com/ExaDev/agent-shim/commit/1b95b3d6c6469b9747996d686da8d284126f783d))
* **frontdoor:** follow a route another door wrote after this door cached a miss ([04a22ae](https://github.com/ExaDev/agent-shim/commit/04a22ae3b76c85367eb7e1d35695c08bb37e577c))
* **frontdoor:** keep a failed route write out of the request that recorded it ([4bc926b](https://github.com/ExaDev/agent-shim/commit/4bc926b661d9aa349b35df81bc4fefab9d61d2d7))
* **frontdoor:** keep a failing stat of the route file from failing a request ([614ecfc](https://github.com/ExaDev/agent-shim/commit/614ecfcc633596d326e4b444c8448de3a6f8b6cc))
* **frontdoor:** keep helpers from failing open on a route store that is unreadable or stale ([336dcb8](https://github.com/ExaDev/agent-shim/commit/336dcb860973087fd5c0bc87c02a3a1caf608796))
* **frontdoor:** key a launch's main-loop route on the capability its request presented ([c51deb2](https://github.com/ExaDev/agent-shim/commit/c51deb271f11bfd49c171bcab3abd4f36f6b9bc2))
* **frontdoor:** key a launch's main-loop route on the launch, not its session id ([ea455d7](https://github.com/ExaDev/agent-shim/commit/ea455d708d40c0fa9ce72d2d71c493f61523939b))
* **frontdoor:** leave the door's transparent-surface session out of the main-loop record ([a8ce305](https://github.com/ExaDev/agent-shim/commit/a8ce3055f1a17887e4c5bb49990b2e5d08d47d7c))
* **frontdoor:** match a model key written with whitespace before its colon ([7ae2e46](https://github.com/ExaDev/agent-shim/commit/7ae2e46c61803261fd784f36bd445f664290ba3b))
* **frontdoor:** never take a request with an agent id for the main loop ([850a36d](https://github.com/ExaDev/agent-shim/commit/850a36d48b97bacf4aa6f5ea239286caf8124f80))
* **frontdoor:** prune a route file left with no registry record ([833f33f](https://github.com/ExaDev/agent-shim/commit/833f33f740288ac017839593bb53217aebe4d467))
* **frontdoor:** read a model name holding an escaped quote whole ([ea57b30](https://github.com/ExaDev/agent-shim/commit/ea57b30675b398e5a52586b6c5e675239d7aba3d))
* **frontdoor:** read the request class strictly and rewrite a helper's model in the body's head ([64465fc](https://github.com/ExaDev/agent-shim/commit/64465fcd161a59eb095393ad26495634de520510))
* **frontdoor:** refuse a router helper with no tier pointer ([beea06d](https://github.com/ExaDev/agent-shim/commit/beea06d4da9ecf858c318f89d81e8f437f85e6c2))
* **frontdoor:** retry a main-loop route write that failed until the durable copy matches ([5c968a9](https://github.com/ExaDev/agent-shim/commit/5c968a91d74fd367c3320a2849772bbb832ebe1e))
* **frontdoor:** route a session's helper requests to its main loop's provider ([5714de8](https://github.com/ExaDev/agent-shim/commit/5714de8c4536ba87d9193ab78f565344a46da5c3)), closes [#744](https://github.com/ExaDev/agent-shim/issues/744)
* **frontdoor:** send a helper that precedes the first main request down the launch's route ([280a2d8](https://github.com/ExaDev/agent-shim/commit/280a2d8258ed1ecd41c6a00ce843abd268869fdc))
* **frontdoor:** write a launch's route file only while its registry record exists ([abef998](https://github.com/ExaDev/agent-shim/commit/abef998f737d71044b601a78d7771573c3ec4709))
* **statusline:** draw a session's model from its main-loop record ([75286d5](https://github.com/ExaDev/agent-shim/commit/75286d573666f0f762c76fd6cb3eea75e6b4ae3b))

### Code Refactoring

* **frontdoor:** drop the helper fallback the provider resolver never reaches ([ba9e973](https://github.com/ExaDev/agent-shim/commit/ba9e973d9346598c887d50e1cf870ac78909cca0))
* **frontdoor:** import the identity store once in the door commands ([d872d4b](https://github.com/ExaDev/agent-shim/commit/d872d4ba7bb9071e4bf5893785fca8db36a2c64a))
* keep the route and request class constants module-internal ([ddd9fd9](https://github.com/ExaDev/agent-shim/commit/ddd9fd91b5e0827dac9e0dbb3f49976d8f3946fd))
* **models:** decide a model name's Claude tier in one place ([5c2f83b](https://github.com/ExaDev/agent-shim/commit/5c2f83b1168ace2f3109cd4eda83eaf4fddb126e))
* **resolve:** iterate the shared tier list when merging a models layer ([8c6ba5c](https://github.com/ExaDev/agent-shim/commit/8c6ba5c27f90eee33d4d3ee9627533173cc257f5))

### Documentation

* **codex:** point the model mapping comment at claudeTierOf ([7e4b80d](https://github.com/ExaDev/agent-shim/commit/7e4b80d5e0c24e0934a8f89b6933d99b94453870))
* define a helper request by its class header or agent id and describe the new route tests ([51ac8bf](https://github.com/ExaDev/agent-shim/commit/51ac8bf3de18233e7c35db2c11663b8194e99ceb))
* describe the main-loop helper limits without counting them ([7d69b3d](https://github.com/ExaDev/agent-shim/commit/7d69b3d57ba8ade59a02ace4bfb29b5d1ce1ef40))
* **frontdoor:** say that only a write evicts a main-loop route entry ([3b83f86](https://github.com/ExaDev/agent-shim/commit/3b83f8605d8e4b6c139b8cac8d59589a67978dfd))
* **frontdoor:** state that RequestScan.model keeps the JSON source form of the name ([43a441e](https://github.com/ExaDev/agent-shim/commit/43a441eb6e5995c238e8a18ae1836de91429f710))
* **launcher:** list the request class hint among what a door launch sets ([3166e66](https://github.com/ExaDev/agent-shim/commit/3166e66841f315cbcb42356b0f8e7c8744523084))
* say how a door follows a route another door wrote ([91438dd](https://github.com/ExaDev/agent-shim/commit/91438dd4ea3807b690f22be231839db2399aa14e))
* say that a classless helper of an earlier launch moves the main-loop record ([659cac4](https://github.com/ExaDev/agent-shim/commit/659cac4d6a79faefd14042488cbe277d6bc89ac0))
* say what a failing stat of the route file does ([f656140](https://github.com/ExaDev/agent-shim/commit/f656140a8a049ab8a48645a0885e4bb713615161))
* say what the door reads per request and what applies at launch ([508178c](https://github.com/ExaDev/agent-shim/commit/508178c5b94d0b050bada3605efc93e0467d9d7b))
* state the final rules for a session's helper requests ([0b1ca26](https://github.com/ExaDev/agent-shim/commit/0b1ca260cbc64761f6289d0fd123581e1ac616d7))
* state what the helper route record cannot promise ([64b56be](https://github.com/ExaDev/agent-shim/commit/64b56be3d871ad5272491225b5146bd81dc61062))
* **usage:** state that a request with only an agent id is classed subagent ([362073c](https://github.com/ExaDev/agent-shim/commit/362073c247efba8d806c94d2338836818d1a7a9e))

### Tests

* **frontdoor:** answer a body that is not JSON with 400 in the fake upstream ([2f8a52c](https://github.com/ExaDev/agent-shim/commit/2f8a52c23557ad1571b0d59f253d5b36f85f6a10))
* **frontdoor:** hold a launch registered since the last rescan by reading its record ([c3810f9](https://github.com/ExaDev/agent-shim/commit/c3810f91452f3055b9aee593ce4f59960350c0d7))
* **frontdoor:** keep every helper-routing case off the real Anthropic API ([5be9fb7](https://github.com/ExaDev/agent-shim/commit/5be9fb79bad3745bf334c6ce6c1e54d2f084d519))
* **frontdoor:** pin a helper's refusal from the provider its main loop was on ([a3205ca](https://github.com/ExaDev/agent-shim/commit/a3205cad929b68c65faf87d37c8050cb4e4473be))
* **frontdoor:** pin a native session's judge request to antigravity/auto ([fd10904](https://github.com/ExaDev/agent-shim/commit/fd109043532ea6b0f30446cf778ecaa7725111f2))
* **frontdoor:** pin that a first lookup drops the entries of ended launches ([f401dce](https://github.com/ExaDev/agent-shim/commit/f401dce625dc60a42a866f8ff88fc63da56c4427))
* **frontdoor:** pin that a retried write's own copy is not read back ([240a743](https://github.com/ExaDev/agent-shim/commit/240a7432416979f6352f0d5bf40c15c0704430fe))
* **frontdoor:** pin the helper model mapping and the usage log's requested model ([408ce77](https://github.com/ExaDev/agent-shim/commit/408ce772031d54275404abaf88008e10cf6e32f5))
* **frontdoor:** rewrite the route store on a provider-to-provider step and report per launch ([fc9f121](https://github.com/ExaDev/agent-shim/commit/fc9f121ec9ac70c18bb43789a7031b7b943af413))
* **frontdoor:** send a helper under a tier model name holding a multi-byte character intact ([1fe02d1](https://github.com/ExaDev/agent-shim/commit/1fe02d16bffb800d01375c36000094186b614aa9))
* **frontdoor:** serve a launch's requests when its route store fails ([fe48e62](https://github.com/ExaDev/agent-shim/commit/fe48e62d00abe1ba9f8e1fb23417a715f583fe09))
* **frontdoor:** write the orphan route file directly so the prune is exercised ([338f2d2](https://github.com/ExaDev/agent-shim/commit/338f2d20c9ef3e7ea14621f296a5ffd089bcc0c5))
* **models:** pin the shared Claude tier function directly ([2765728](https://github.com/ExaDev/agent-shim/commit/2765728330b83ff47cce54c601006115fb6473a3))
* **usage:** pin that the middleware copies a request class into the record ([55a8674](https://github.com/ExaDev/agent-shim/commit/55a86742eff56a77ba56e1e4cfcd5745790bf901))

## [14.0.4](https://github.com/ExaDev/agent-shim/compare/v14.0.3...v14.0.4) (2026-11-10)

### Bug Fixes

* **ci:** accept the bare broken pipe message for brew install too ([baedc74](https://github.com/ExaDev/agent-shim/commit/baedc7455679bece2455edc8801d8386cc6e9a19))
* **ci:** refuse an unprefixed broken pipe line from brew ([c58382c](https://github.com/ExaDev/agent-shim/commit/c58382ccb6f06e27aaf4d7571060814ef51cf5e8))
* **ci:** tolerate brew tap's broken pipe when the tap is in place ([54c876b](https://github.com/ExaDev/agent-shim/commit/54c876b8b9c25b238bb923e3faec642e5e04dd8a))

## [14.0.3](https://github.com/ExaDev/agent-shim/compare/v14.0.2...v14.0.3) (2026-11-10)

### Bug Fixes

* **frontdoor:** judge a multi-address dial by its attempts and remember excluded source ports ([e2a373d](https://github.com/ExaDev/agent-shim/commit/e2a373d90f146b4fb07b7b1321ac85d899b98fa8))
* **frontdoor:** move past a Windows excluded source port in the dial rotation ([cd485c4](https://github.com/ExaDev/agent-shim/commit/cd485c438382e1e6c60f2dd28058344a66466347))
* **frontdoor:** retry the next source port when any attempt of a multi-address dial failed on it ([9a32459](https://github.com/ExaDev/agent-shim/commit/9a3245963020cecf64c0d31efb5516a82953fbb0))
* **headroom:** judge no allowlist rule where headroom cannot be served ([5b22aff](https://github.com/ExaDev/agent-shim/commit/5b22afff699778cb18d6afaadc3033d806b3c843))

### Continuous Integration

* dial a loopback listener from the Windows smoke jobs ([7222460](https://github.com/ExaDev/agent-shim/commit/72224607b4d1c7fa337b772ecf5d2537fda56d00))
* end the Windows dial smoke step with a stated success ([4715181](https://github.com/ExaDev/agent-shim/commit/4715181397f5ecf5603f0946d876c0718b723063))
* report what doctor printed when the Windows dial smoke step gets no report ([999ac25](https://github.com/ExaDev/agent-shim/commit/999ac255f27b6d16a5cb42fbf9ec1329a92bc84d))

### Tests

* **ci:** run the Windows dial smoke script over a stub binary under pwsh ([244ea70](https://github.com/ExaDev/agent-shim/commit/244ea706f3dd309e1f3f3fdb4f28cbdd66494601))
* **ci:** title the dial smoke script test for what it enforces ([f4ea770](https://github.com/ExaDev/agent-shim/commit/f4ea7705c4e62a3d70de5a0dbf609d8c5e37ab8c))
* **doctor:** run the real-wired report as win32 does, with no POSIX user id ([61cebab](https://github.com/ExaDev/agent-shim/commit/61cebab7252991dad8cee0728bd1e6910b9e4957))

## [14.0.2](https://github.com/ExaDev/agent-shim/compare/v14.0.1...v14.0.2) (2026-11-10)

### Bug Fixes

* **frontdoor:** accept an underscore in a CONNECT host label ([ce8ca99](https://github.com/ExaDev/agent-shim/commit/ce8ca99e860999d97518edba4a281599675f32f1))
* **frontdoor:** dial a CONNECT to an IPv6 literal without its brackets ([68a03e4](https://github.com/ExaDev/agent-shim/commit/68a03e4e09fa02d123d120039f6ae33049fe4c53))
* **frontdoor:** dial one host the same whichever way it is spelt ([cf18edb](https://github.com/ExaDev/agent-shim/commit/cf18edb7f6bcf42867721a6217a3ff61459bf4b6))
* **frontdoor:** keep parseConnectTarget returning undefined for a refused authority ([c52d7e0](https://github.com/ExaDev/agent-shim/commit/c52d7e08455d537497706eed02870f29c679ab35))
* **frontdoor:** refuse a CONNECT host that is not a name or a dotted-decimal address ([e2649f0](https://github.com/ExaDev/agent-shim/commit/e2649f01a78c299341f089b91782e12cc85b43e0))
* **lint:** allow ipv6Groups to split an address at its colons ([9929be5](https://github.com/ExaDev/agent-shim/commit/9929be54a0b28a2aac87885c7c7a3859d3cadbef))
* **lint:** refuse every way of building a dial target from a URL host or a colon cut ([e58165a](https://github.com/ExaDev/agent-shim/commit/e58165ac145e73f02bf1e1b7a46e73c249166d16))
* **lint:** see regex cuts and const keys, and exempt only the outermost function ([e175fef](https://github.com/ExaDev/agent-shim/commit/e175fef124fedcc5cf567d9eb36a2c9b78b06f6d))

### Code Refactoring

* **config:** share one DNS name grammar between CONNECT hosts and NO_PROXY entries ([2cda08d](https://github.com/ExaDev/agent-shim/commit/2cda08d19bc5f83086dc2f16a73b2bf20752ee03))

### Documentation

* describe the CONNECT authority grammar and the 400 refusal ([ce33218](https://github.com/ExaDev/agent-shim/commit/ce33218c42b0834406ac7786493f807a15a0c1b3))
* state which NO_PROXY spellings the shared host grammar refuses and why ([26abf2e](https://github.com/ExaDev/agent-shim/commit/26abf2ef2d9d7347853e5d23f2ddb5aef5311f18))

### Tests

* **config:** pin an uppercase hexadecimal last label as refused ([b18c4e3](https://github.com/ExaDev/agent-shim/commit/b18c4e3f77dc260fe39f6db3fa1e3ac5fb85807a))
* **frontdoor:** pin that a refused CONNECT authority is never quoted back ([90f8067](https://github.com/ExaDev/agent-shim/commit/90f8067df1c1726b246b7fd25e2aaeb0bfc4cc0f))
* **frontdoor:** pin the DNS name limits as literals and add underscore hosts to the table ([dc1eb02](https://github.com/ExaDev/agent-shim/commit/dc1eb026041dfa0cf6183ba32c557dd6e2c8d700))
* **frontdoor:** pin the refusal header on a malformed CONNECT authority ([1609309](https://github.com/ExaDev/agent-shim/commit/1609309148a5d2c98ec05ab27b012a3d80bea83e))

## [14.0.1](https://github.com/ExaDev/agent-shim/compare/v14.0.0...v14.0.1) (2026-11-09)

### Documentation

* say exactly what the Homebrew guard tests check ([22c12fe](https://github.com/ExaDev/agent-shim/commit/22c12feb4b6607f219854cbb045c735b1a1afca8))

### Continuous Integration

* judge every Homebrew install by its version, and match the real broken-pipe signature ([e2a2563](https://github.com/ExaDev/agent-shim/commit/e2a256371960219ed17de685eeff5e49ad4baf99))
* match brew's broken pipe line as Actions renders it, and compare the version from stdout ([704fec4](https://github.com/ExaDev/agent-shim/commit/704fec444c79be2b66da0b87fa25ca75c8bfed36))
* strip colour from brew's broken pipe line before matching it ([fee2991](https://github.com/ExaDev/agent-shim/commit/fee2991437363461567fd426620485e0ef1a92b4))
* tap and install the Homebrew formula with brew's output off the runner pipe ([932381c](https://github.com/ExaDev/agent-shim/commit/932381c22b37d828a3b9112922f4f71c2e7c8605))
* verify the Homebrew install through the shared step in every job ([0613a5a](https://github.com/ExaDev/agent-shim/commit/0613a5a7f2b952578beb001f32f41a398ee726cc))

### Tests

* **ci:** find each Homebrew verification job by id and refuse brew calls in any shape ([63c4d8c](https://github.com/ExaDev/agent-shim/commit/63c4d8ca0de436d2a7c339a0fe7f916074140daf))

## [14.0.0](https://github.com/ExaDev/agent-shim/compare/v13.0.0...v14.0.0) (2026-11-09)

### ⚠ BREAKING CHANGES

* **frontdoor:** the library no longer exports DoorReportUnavailableError, and the
  ControlApiDeps checkReport and doctorReport dependencies now return promises that resolve to
  the report as JSON and take the caller's abort signal. A host that supplied synchronous
  collectors, or caught DoorReportUnavailableError, supplies asynchronous ones and catches
  DoorWorkerBusyError (answered as a retryable SERVICE_UNAVAILABLE) instead.

### Features

* **frontdoor:** note blocking steps and wait for a probe verdict in slices ([d3dfa3b](https://github.com/ExaDev/agent-shim/commit/d3dfa3b107285d107cdaf6be4220241d45558284))
* **frontdoor:** run blocking door work in a worker thread of the door itself ([19683a1](https://github.com/ExaDev/agent-shim/commit/19683a1856407ec4017e3d74c944692ecc0fe49f))

### Bug Fixes

* **frontdoor:** bound the worker watchdog and the launch's catalogue wait on the monotonic clock ([19f9506](https://github.com/ExaDev/agent-shim/commit/19f950634e5e58345dfd2c5217453fed34fe98a5))
* **frontdoor:** carry no worker message across the door boundary ([8eba29a](https://github.com/ExaDev/agent-shim/commit/8eba29adc44aaf40905cb40284c01b93c905dddc))
* **frontdoor:** collect the check and doctor reports in the door's worker threads ([d570d21](https://github.com/ExaDev/agent-shim/commit/d570d213866b430843a3a19aed063ebc1da786b5))
* **frontdoor:** derive the door worker bounds and give every blocking step a timeout ([561c6be](https://github.com/ExaDev/agent-shim/commit/561c6bed522a7c5eca201865e1090e7ab79f4aed))
* **frontdoor:** fail a door worker flight whose thread cannot be created or watched ([7b8b34f](https://github.com/ExaDev/agent-shim/commit/7b8b34fb2c6b7498f98740bd59d2211e5896634c))
* **frontdoor:** keep an absent abort signal absent ([fdc7f59](https://github.com/ExaDev/agent-shim/commit/fdc7f59d4eac0736a12bf032aa3630b2a7028e52))
* **frontdoor:** keep the door worker host's books through cancel, stop and a stuck thread ([05a6c89](https://github.com/ExaDev/agent-shim/commit/05a6c898c09a2c2e84dfe63b728bd451a6f9df75))
* **frontdoor:** name every door worker failure by kind, log it and answer it as a status ([c27a5c1](https://github.com/ExaDev/agent-shim/commit/c27a5c157e07b63e909a6bc7846b1fdda33caa1d))
* **frontdoor:** refresh provider catalogues in the door's worker, not a spawned copy ([f6f9618](https://github.com/ExaDev/agent-shim/commit/f6f9618aff2f6ba61a4f924ab61b50b848e3ee08))
* **frontdoor:** tell a door worker the door's own executable paths ([f314a86](https://github.com/ExaDev/agent-shim/commit/f314a8651807f836d846a97ee5ec87ff42407fe5))
* **keychain:** give the Keychain calls that can wait on a person a person-sized bound ([65b81e8](https://github.com/ExaDev/agent-shim/commit/65b81e870a988ffae8c842ceb8375c691a3b1d59))
* **lint:** refuse every way of substituting a signal nothing can abort ([bc380ca](https://github.com/ExaDev/agent-shim/commit/bc380cae39c296c7c7fe928b9818fab38a8bf29c))

### Code Refactoring

* **frontdoor:** keep isIdentifier private to the worker protocol module ([7648a8d](https://github.com/ExaDev/agent-shim/commit/7648a8dfa321faf0f2f22614df06e08cad4a9c2f))

### Documentation

* **frontdoor:** say once under what environment the door collects check and doctor ([61ad7af](https://github.com/ExaDev/agent-shim/commit/61ad7afeba122532def4e9dd7e9635df95f04a3c))
* limit the removed-build claim to the tasks the door runs in workers ([d0df8dc](https://github.com/ExaDev/agent-shim/commit/d0df8dc2112af00b100ef16a0133aeb77597e690))
* say that system sleep stretches a monotonic deadline and never shortens it ([ac2da0a](https://github.com/ExaDev/agent-shim/commit/ac2da0ae9a221ea11b5a8e8b31e12138e01c2a78))

### Tests

* **frontdoor:** cover the real door worker host and the one place the door builds it ([9519167](https://github.com/ExaDev/agent-shim/commit/9519167ccf8b1fc7b7e346bbd524531c5dc30275))
* **frontdoor:** cover the worker entry's check, doctor, unknown task and heartbeat wiring ([7ce6cd2](https://github.com/ExaDev/agent-shim/commit/7ce6cd21673bf26489ec42d9b7e24454b89f5090))
* **frontdoor:** do not expect a Claude home to hold entries in the worker bundle test ([e404f2a](https://github.com/ExaDev/agent-shim/commit/e404f2aae706e44ce614afbebd9527b577e4f77f))
* **frontdoor:** lay the plain-bundle install out as npm does in the worker path test ([dc21b6d](https://github.com/ExaDev/agent-shim/commit/dc21b6d06ea5d387cf7cd37e64ef30b567d7dddd))
* **frontdoor:** show the door thread free by timer ticks against a blocked control ([35bd526](https://github.com/ExaDev/agent-shim/commit/35bd526cd39604c743853473fe65b7678d8616ec))
* **frontdoor:** stop claiming a process role in the worker bundle test ([e869a99](https://github.com/ExaDev/agent-shim/commit/e869a9980edfeeaec31ada8364c9542daee792e5))

## [13.0.0](https://github.com/ExaDev/agent-shim/compare/v12.2.0...v13.0.0) (2026-11-09)

### ⚠ BREAKING CHANGES

* **launch:** a launch on an http provider whose base URL accepts no connection no longer exits
  1; it prints the warning and starts the session. A script that relied on the exit status should
  run `agent-shim check --strict` in the launch directory, which selects the identity, configuration
  profile and provider the way a launch there does and fails when that provider is unreachable. It
  cannot be told a --provider, --no-provider or --config-profile given to the launch itself (for a
  launch given --no-provider, which probes nothing, it still fails for the directory's provider),
  and --strict also fails on any other warning in the report.
  The PrepareLaunchParams option probeBaseUrl, which took a probe that waits, is replaced by
  startBaseUrlProbe, which takes one that returns a started probe to be read later.

### Bug Fixes

* **frontdoor:** answer a dial that rejects with its reason, and refuse port 0 in a base URL ([f11d69a](https://github.com/ExaDev/agent-shim/commit/f11d69ac5aeadb7679d6d07ec1bfc469869ebc71))
* **frontdoor:** answer check.run and doctor.run as unavailable instead of faulting ([1eb1520](https://github.com/ExaDev/agent-shim/commit/1eb1520fc91496630aa01aaed7f1788105ba3cb8))
* **frontdoor:** answer the door's lookup in the shape node asks for ([b55e7f7](https://github.com/ExaDev/agent-shim/commit/b55e7f7927f371caeb0369f44c1436df2cf971d7))
* **frontdoor:** dial an IPv6 literal base URL by its address, as the probe does ([42b0e96](https://github.com/ExaDev/agent-shim/commit/42b0e9613fc763ef15163f3e59c428c9a78451ca))
* **frontdoor:** give the reason of a dial that failed on every address of a name ([2cba145](https://github.com/ExaDev/agent-shim/commit/2cba145cf3285b6841030d9d57fad771ad4e6db2))
* **frontdoor:** hint at DNS A records only for a name that is absent ([a5034a1](https://github.com/ExaDev/agent-shim/commit/a5034a175a2db88d7733094a9157ec0ddec5790e))
* **frontdoor:** leave the local end of the connection out of a dial failure reason ([cb2699c](https://github.com/ExaDev/agent-shim/commit/cb2699c05472192471404fc99657232402ed95ed))
* **frontdoor:** name the failure of an upstream request whose error has no message ([9c48e60](https://github.com/ExaDev/agent-shim/commit/9c48e60088a19c36ad9785cf587a5f844ba08a10))
* **frontdoor:** probe a base URL with the door's own dial, in a worker whose verdict cannot be lost ([c581594](https://github.com/ExaDev/agent-shim/commit/c5815949b96363a8994fa7240443f6cb52be3972))
* **frontdoor:** refuse a v4-mapped IPv6 literal that URL parsing writes in hex ([b7a5b21](https://github.com/ExaDev/agent-shim/commit/b7a5b2187b191928fa6c35919bbf722bbd0707f5))
* **frontdoor:** resolve localhost and the names under it as loopback in the door's lookup ([f0e24ef](https://github.com/ExaDev/agent-shim/commit/f0e24eff27ee94d41eddfd67862eb77830183501))
* **frontdoor:** say the door resolves names through DNS A records only when one does not resolve ([a881a94](https://github.com/ExaDev/agent-shim/commit/a881a94e94c34f734e01edd58e93c70670d118d9))
* **frontdoor:** turn a worker that cannot start or ends without a verdict into a failed probe ([6f2171b](https://github.com/ExaDev/agent-shim/commit/6f2171b477b71e5cbe0502abc8c6065dcd8de15a))
* **frontdoor:** write the probe's embedded functions without async or class fields ([33d4b1c](https://github.com/ExaDev/agent-shim/commit/33d4b1c0bb3fa645926446f8c2aac1a4e972ab26))
* **identity:** print the credential summary, not the stored block, in identity add and set JSON ([48cfa5c](https://github.com/ExaDev/agent-shim/commit/48cfa5c4386088fe2c9783534132deea251a6e0e))
* **launch:** overlap the provider probe with the daemons' bring-up ([7093666](https://github.com/ExaDev/agent-shim/commit/709366665964aa469fc6f20ddf2b4a1e6daf9c21))
* **launch:** warn on an unreachable provider and launch anyway ([3ea0d0e](https://github.com/ExaDev/agent-shim/commit/3ea0d0e1fe745cb3385796926e9f944752ebaab0))
* **launch:** write the launch report and every launcher line to standard error ([3097486](https://github.com/ExaDev/agent-shim/commit/309748680e1d13a7944494fe9e38cd771895c492))
* **providers:** bound connectTimeoutMs by the longest timer delay ([def3689](https://github.com/ExaDev/agent-shim/commit/def36891b264c5e28b5f05b6e960517f2d54b9e7))
* **providers:** name a base URL without its userinfo or query in the JSON a write prints ([cb06c90](https://github.com/ExaDev/agent-shim/commit/cb06c90a003a6a98910d52c0a95b6b9fb439e0bc))
* **providers:** name a base URL without its userinfo or query wherever it is printed ([5750e17](https://github.com/ExaDev/agent-shim/commit/5750e17fb07efb2d7351e31519104a420740f676))
* **providers:** print the provider view, not the stored file, in the JSON a write prints ([bd21e3d](https://github.com/ExaDev/agent-shim/commit/bd21e3d847a588d3792400d3c8c0d6d1588eb65a))
* **providers:** refuse a base URL no listener can have when it is written ([63bee85](https://github.com/ExaDev/agent-shim/commit/63bee85efeb0002c04e11c5c360202354587495e))

### Code Refactoring

* **probe:** reuse StartedProbe for a started one-URL probe ([bd01f3e](https://github.com/ExaDev/agent-shim/commit/bd01f3ecfd8b5deef3900584f1a86e7e9a702ca9))

### Documentation

* describe the door's report procedures as unavailable and name probe limits by constant ([4ac68df](https://github.com/ExaDev/agent-shim/commit/4ac68df5c243d16eba5be917d304df47305ab25c))
* describe the provider reachability sources and tests ([41b86c6](https://github.com/ExaDev/agent-shim/commit/41b86c668b590812f18b24921ca776f74a74cfa2))
* drop the proxy example from the reasons the launch probe can be wrong ([98bbe1c](https://github.com/ExaDev/agent-shim/commit/98bbe1c9bc4c8b9b2175f72d3d0e10a7d31e0d2a))
* say what check --strict sees of a launch that was given flags ([ae52c19](https://github.com/ExaDev/agent-shim/commit/ae52c19bbe42e445f789a783744035c589bb5666))
* say which launch overrides check --strict cannot see ([d7df82c](https://github.com/ExaDev/agent-shim/commit/d7df82c65f43444e63e656093b040d65ca881f4e))
* state the probe batch's rounds, and name ClaudeLaunchPlan in the library surface ([ef00a2a](https://github.com/ExaDev/agent-shim/commit/ef00a2afa2e48989ba3cd800a944d7d37acbc99b))

### Tests

* **frontdoor:** dial from a bindable source-port range in the lookup-shape test ([532edd4](https://github.com/ExaDev/agent-shim/commit/532edd47ab401877278fb6bb5f17cbae287ba0a1))
* **frontdoor:** dial the lookup-shape test from ports below every ephemeral range ([8f80d6e](https://github.com/ExaDev/agent-shim/commit/8f80d6ea86ac058517e0abbff08151e23e470794))
* **frontdoor:** give the real-listener probe tests a bound a loaded host cannot trip ([d7d3b45](https://github.com/ExaDev/agent-shim/commit/d7d3b45a01e0ba95be7aa7320d97cf2a16ae7540))
* **frontdoor:** pin the reason of an unreachable upstream and of an empty dial rejection ([fad45a0](https://github.com/ExaDev/agent-shim/commit/fad45a0541fa2e7a5d3a52338054b215843a5f40))
* **frontdoor:** reject a stand-in bind that fails instead of waiting on it forever ([0f2d082](https://github.com/ExaDev/agent-shim/commit/0f2d082544f7f451a3c3f056374bc692dfa887ce))
* **frontdoor:** report the IPv6 pass-through test as skipped where ::1 cannot bind ([371be5e](https://github.com/ExaDev/agent-shim/commit/371be5eee1f5d81133fc2d79d66d031c25c55884))
* **probe:** assert wait outcomes instead of elapsed time ([d3a06ce](https://github.com/ExaDev/agent-shim/commit/d3a06ce6c14005201fbf3daedffad0786c62f872))
* **probe:** drop the elapsed-time tripwire between probe tests ([2535d60](https://github.com/ExaDev/agent-shim/commit/2535d60bcf4e7e163a33e8dedd41d4119fc7bfcc))
* **probe:** pin the batch key to the bound and the verdict order to the targets ([136c051](https://github.com/ExaDev/agent-shim/commit/136c051d407ee4b77c0a04806d16d63420b33a4d))
* **probe:** say what the lost-wake bound's assertions now require ([643d410](https://github.com/ExaDev/agent-shim/commit/643d410eee25e1c26e26079319735bc3aa93e5a9))
* stop a lost wake of the probe waiter from stalling the suite ([aebb5e4](https://github.com/ExaDev/agent-shim/commit/aebb5e46b9004767cf82c0d085354793b22392e2))

## [12.2.0](https://github.com/ExaDev/agent-shim/compare/v12.1.0...v12.2.0) (2026-11-08)

### Features

* **doctor:** fail a provider whose base URL accepts no connection ([f26ba6f](https://github.com/ExaDev/agent-shim/commit/f26ba6f558b6cbb7e4342c6d18588d8522e6b6c4)), references [#752](https://github.com/ExaDev/agent-shim/issues/752)
* **launch:** refuse a launch on a provider whose base URL is unreachable ([ec2154f](https://github.com/ExaDev/agent-shim/commit/ec2154f141fb9a9553c04268af16f03e717fc927)), references [#752](https://github.com/ExaDev/agent-shim/issues/752)
* **providers:** add a per-provider connect timeout ([6647937](https://github.com/ExaDev/agent-shim/commit/664793705ab1d69dc7e85b75f45212c9b2d6f9ba)), references [#752](https://github.com/ExaDev/agent-shim/issues/752)

### Bug Fixes

* **frontdoor:** give up on a provider connect after its bound and name it ([15a7213](https://github.com/ExaDev/agent-shim/commit/15a7213e5fb6a106bf406b19c6fabc7641a256d4)), references [#752](https://github.com/ExaDev/agent-shim/issues/752)

### Documentation

* describe the provider connect timeout and its reports ([2056a73](https://github.com/ExaDev/agent-shim/commit/2056a73c250a9372c01ce495cd6e1229fee83efd)), references [#752](https://github.com/ExaDev/agent-shim/issues/752)

## [12.1.0](https://github.com/ExaDev/agent-shim/compare/v12.0.1...v12.1.0) (2026-11-08)

### Features

* **launcher:** resolve the provider of each pool member's launch without a credential ([4a89e2e](https://github.com/ExaDev/agent-shim/commit/4a89e2e9cdec1cc4118b397089a326e33ac1e2f9))
* **library:** export the provider resolver that pool reports rank on ([d2af29d](https://github.com/ExaDev/agent-shim/commit/d2af29d123298cf60d6509eaa5fa0d4ab2c56a38))
* **pool:** rank `pool pick`, `check` and the door's pool report on the launch provider ([14ce2a7](https://github.com/ExaDev/agent-shim/commit/14ce2a71bc8aa396eb13ef1789d9e9274b816131))
* **usage:** load and rank pool members for the provider each launch spends ([7060f38](https://github.com/ExaDev/agent-shim/commit/7060f3867f942695358a9ffbec6684439f17f0dc))
* **usage:** rank a pool member on the quota of the provider its launch spends ([e79d30d](https://github.com/ExaDev/agent-shim/commit/e79d30d80d16f0bde21e531331187d1094e3f856))

### Bug Fixes

* **launcher:** leave members ranked on a provider out of the pre-launch Claude usage refresh ([6f353a8](https://github.com/ExaDev/agent-shim/commit/6f353a8a9dde6230d3c8fea9c325b6bd995ec74a))
* **launcher:** pick a pool member before judging it on a Claude account the launch will not use ([a18586b](https://github.com/ExaDev/agent-shim/commit/a18586b6da4c62fbb7c4fa03deafa34e2be15984))
* **launcher:** rank a pool member with an unreadable provider file as unknown ([3161743](https://github.com/ExaDev/agent-shim/commit/3161743625c734d5e9cd0b09da665a7940695380))
* **launcher:** rank the identity picker's entries on the provider the launch spends ([778719d](https://github.com/ExaDev/agent-shim/commit/778719d921672019e711764350f1528c4cab4f60))
* **usage:** rank a provider that bills by use and reports no windows as billed by use ([77b9df7](https://github.com/ExaDev/agent-shim/commit/77b9df721a288d6ce55bd03260b60ff4c1295979))
* **usage:** rank a spent provider window with no reset time as ineligible ([058160f](https://github.com/ExaDev/agent-shim/commit/058160f71615b75da209fec604b961430c530aa7))

### Documentation

* **pool:** describe ranking a pool on the provider a launch spends ([002f474](https://github.com/ExaDev/agent-shim/commit/002f474fe0ed1a3850c3673b0468dcd434602282))
* **supervise:** say why a supervised move ranks on the Claude account ([3f9f7c0](https://github.com/ExaDev/agent-shim/commit/3f9f7c0138fd3dd1d54fecdd99ed18f99c035e3f))
* **usage:** say why members sharing a provider credential are not grouped ([3f416bd](https://github.com/ExaDev/agent-shim/commit/3f416bd95be735c1f35a1355eb3e06e0e28ac956))

### Tests

* **library:** list the provider resolver among the documented entry points ([d99b248](https://github.com/ExaDev/agent-shim/commit/d99b248a4276f5fae0e064fed5de5c6810c9edbe))

## [12.0.1](https://github.com/ExaDev/agent-shim/compare/v12.0.0...v12.0.1) (2026-11-07)

### Bug Fixes

* **launcher:** keep the run options type internal to the ports module ([3e22961](https://github.com/ExaDev/agent-shim/commit/3e229610de821c94f103186aa7ee3c3e236d8e02))
* **launcher:** run a provider launch without Remote Control when the stored login is unusable ([589e50f](https://github.com/ExaDev/agent-shim/commit/589e50f3f7037ef93272f92492342cf790ef972c))

### Documentation

* say a provider launch also drops Remote Control for a stored login that is no longer usable ([bd5652f](https://github.com/ExaDev/agent-shim/commit/bd5652f4cf2f855d6e71b897a992f0289ca8cef9))

## [12.0.0](https://github.com/ExaDev/agent-shim/compare/v11.90.0...v12.0.0) (2026-11-07)

### ⚠ BREAKING CHANGES

* a pending Remote Control request no longer disappears from
  rc pending, the typed API or the web page fourteen seconds after it is
  observed; it stays listed until it is answered, withdrawn, the worker
  reports idle or a new worker, or its session ends.
* **frontdoor:** pending control requests no longer expire after fourteen
  seconds, the library no longer exports RC_PENDING_DEADLINE_MS, the
  pending-retired session event's reasons are answered, withdrawn,
  worker-stopped and session-ended, with expired removed, and RcAnswerDeps
  (taken by answerRcControlRequest and exported from the library) now requires
  claimPending and pendingToolInputOf.

### Features

* **frontdoor:** list a pending question's options and answer it by choosing them ([9ee9c8b](https://github.com/ExaDev/agent-shim/commit/9ee9c8b74c40f2071e59efca5e3f1c06bd399ad3))

### Bug Fixes

* **frontdoor:** answer an approval past the parse cap again ([5755b4a](https://github.com/ExaDev/agent-shim/commit/5755b4a5b3375d34627172cfbdac1b36ccc920a5))
* **frontdoor:** count a dropped request once however long its id ([944ff8f](https://github.com/ExaDev/agent-shim/commit/944ff8f9f235f39cc8845d5229120644cd9cb66b))
* **frontdoor:** dismiss a question the door cannot answer ([a323fc6](https://github.com/ExaDev/agent-shim/commit/a323fc62c7ec19681c8c299087a6c916b4b16701))
* **frontdoor:** keep a control request pending until the worker resolves it ([04e2d2d](https://github.com/ExaDev/agent-shim/commit/04e2d2dd1690d7798aef171de2f00b3201aaaee0))
* **frontdoor:** keep a web client pick across the pending poll ([8b6239a](https://github.com/ExaDev/agent-shim/commit/8b6239afd82222004437cc7c2f0e565abd4c7c1a))
* **frontdoor:** order requests against an idle registration by observation ([065f349](https://github.com/ExaDev/agent-shim/commit/065f3494ca3876f95fcaa31d85f97533be37332a))
* **frontdoor:** refuse a question the door cannot answer faithfully ([63cef3e](https://github.com/ExaDev/agent-shim/commit/63cef3ec4a4aa4c2ba6037acbb22e4fae7d70f3d))
* **frontdoor:** retire a pending request only when the worker stops waiting ([6d2c2f2](https://github.com/ExaDev/agent-shim/commit/6d2c2f292d4ae2cca7f38bd6e8fb03b143ebaa3b))
* **frontdoor:** say the oversized mark and the tombstone bound as built ([8324163](https://github.com/ExaDev/agent-shim/commit/8324163675cc20867914537f18d4733f66ddf3c7))
* **frontdoor:** say where requests past the pending cap were dropped ([b975add](https://github.com/ExaDev/agent-shim/commit/b975add33f8c66459c843b097809fc2494901822))
* **frontdoor:** show why the web page cannot answer a question ([84fcaf0](https://github.com/ExaDev/agent-shim/commit/84fcaf02682c5875a0ee01dab87471d702b91ae5))
* **frontdoor:** write one answer per pending request at a time ([9f6be12](https://github.com/ExaDev/agent-shim/commit/9f6be123aa9567cd8d1dcf0c759985c73fee4596))

### Code Refactoring

* **frontdoor:** remember retired request ids in an ordered set ([bd4cefb](https://github.com/ExaDev/agent-shim/commit/bd4cefb3e8b05fb9e3d0e122e8e3a70df04f96ad))

### Documentation

* describe dropped requests, the question types and the page's tests ([9af5a22](https://github.com/ExaDev/agent-shim/commit/9af5a22afe8159a59c0c9b4230134462314a24e2))
* state the pending retirement rules and the per-mode support as built ([b661a0e](https://github.com/ExaDev/agent-shim/commit/b661a0ef29742d5238fe5ff89e1a586593504284))
* state the retired-request bound in the session events reference ([6470aea](https://github.com/ExaDev/agent-shim/commit/6470aea36f07cd9174200972cb693128df0332fa))

### Tests

* **frontdoor:** capture a live free-text answer to a question ([859ed45](https://github.com/ExaDev/agent-shim/commit/859ed45273a69d45e5a200246854f3e8188a0e77))
* **frontdoor:** check the question path against a captured 2.1.319 exchange ([7870a13](https://github.com/ExaDev/agent-shim/commit/7870a131537e4049c4530f6f3b23d3da08442ce8))
* **frontdoor:** count a dropped request once across both channels ([a7c0484](https://github.com/ExaDev/agent-shim/commit/a7c0484d1ff98f6d3db1b9948eafe4a776fe4370))
* **frontdoor:** cover questions and choices on the REST route and MCP tool ([019dd31](https://github.com/ExaDev/agent-shim/commit/019dd3196d2e151b0a74aa9a238b613279662917))
* **frontdoor:** cover questions and choices through the typed API client ([b7d62a7](https://github.com/ExaDev/agent-shim/commit/b7d62a75217370e282b481ea234701e698ccf67c))
* **frontdoor:** give the question cases the goal and compaction operations ([0bc4c4c](https://github.com/ExaDev/agent-shim/commit/0bc4c4c5dc0f81da6e489f9dcf7e8b41bb8ac703))
* **frontdoor:** release the answer claim when the write fails ([0437a9f](https://github.com/ExaDev/agent-shim/commit/0437a9f2d10180546493da3769b79e8c338bbc5b))
* **frontdoor:** resolve the captured answer through the door's own path ([5324635](https://github.com/ExaDev/agent-shim/commit/532463582272a8e3668536c26cbe1cc82503e4c9))
* **mcp:** list a pending question through the rc_pending tool ([421b6b2](https://github.com/ExaDev/agent-shim/commit/421b6b2873445eb92defb60eea6468a368265276))

## [11.90.0](https://github.com/ExaDev/agent-shim/compare/v11.89.1...v11.90.0) (2026-11-07)

### Features

* give every supervised launch an in-process control channel ([d55b60a](https://github.com/ExaDev/agent-shim/commit/d55b60acfdae3dac61f85c6b3f8a28d657bd02a8))
* read, set and clear a session's goal and compact it over Remote Control ([529a627](https://github.com/ExaDev/agent-shim/commit/529a62790067b6a1b1e45066c14bd1da614fcfd6)), closes [#723](https://github.com/ExaDev/agent-shim/issues/723)
* route goal and compaction verbs through each session's own channel ([95c2068](https://github.com/ExaDev/agent-shim/commit/95c20684936f4f1a2dd7c74636254a597f2b417b))

### Bug Fixes

* accept only literal loopback addresses for the self-hosted dial ([0764778](https://github.com/ExaDev/agent-shim/commit/0764778dbf87ebf2211501aabb7ba7ad7dcad801))
* bound a supervised session's goal and compaction requests by the wait ([eacce59](https://github.com/ExaDev/agent-shim/commit/eacce59c233e1c2656e755d240e252a9ee16ffc8))
* bound compaction instructions by what a request can carry ([7d9b012](https://github.com/ExaDev/agent-shim/commit/7d9b012d99aebb6768717c9855f92596c66899d5))
* bound each goal verb by one wait and refuse inputs it cannot confirm ([8a2c774](https://github.com/ExaDev/agent-shim/commit/8a2c774c800894c272932b4d70d8d83820a0a0bb))
* clean up what the control channel leaves behind ([7f08f6f](https://github.com/ExaDev/agent-shim/commit/7f08f6f7ae7093d4925773da6b45563501bd6f24))
* give the library no way to name another client platform ([dfc8f6f](https://github.com/ExaDev/agent-shim/commit/dfc8f6f2dfd005a5e4cca9a64de4ce66f33a35b8))
* join a Remote Control session to its launch by bridge rows alone ([daae4ac](https://github.com/ExaDev/agent-shim/commit/daae4ac550777bf4b1f25511b54d91e8952d9d42))
* keep the door's own client writes out of the observed client platform ([29f4a54](https://github.com/ExaDev/agent-shim/commit/29f4a543815f6edf9b242256151290113ac34c6e))
* list control results before requests when removing orphans ([9903f94](https://github.com/ExaDev/agent-shim/commit/9903f945dfd213e66723c67aaec712d8020cbe55))
* load the session control plugin under Claude Code 2.1.319 ([7afba94](https://github.com/ExaDev/agent-shim/commit/7afba948a070058fc135cb0aaf135a577dbc7565))
* make the directives grant take effect only beside remote-control ([77ec839](https://github.com/ExaDev/agent-shim/commit/77ec839e0753b299e543854af4d1c5b0134ed17c))
* name why the self-hosted surface is unbound in the refusal ([31dee54](https://github.com/ExaDev/agent-shim/commit/31dee54e0ae31e0798ca64df63f8355b86c0e593))
* never send a person's-app command to the real host when self-hosting ([59a46ce](https://github.com/ExaDev/agent-shim/commit/59a46cecee2ae96a1ee01981f9d691af5304f48c))
* raise the typed API client's header timeout only for session verbs ([6d6f004](https://github.com/ExaDev/agent-shim/commit/6d6f004f20ed4d7e10cd6375fd33a5e231ee4e44))
* read supervised transcripts by their appended tail, asynchronously ([96dc3b7](https://github.com/ExaDev/agent-shim/commit/96dc3b728299c0b0ba8c81151b395880b8f090f6))
* run control-plugin requests oldest first and expire abandoned ones ([1dbefae](https://github.com/ExaDev/agent-shim/commit/1dbefae5ca1c943482bb4fa322d4e2e079317671))
* stamp client events with the writer's client platform when self-hosting ([835d073](https://github.com/ExaDev/agent-shim/commit/835d073d600c9b04d8e1d94c7ed282cccca5ac0c))
* take a self-hosted client event's platform from its header alone ([10f744c](https://github.com/ExaDev/agent-shim/commit/10f744ce787cab9762e2464cda608558e82e8698))
* take a self-hosted teleport write's platform from its header too ([4fe5fee](https://github.com/ExaDev/agent-shim/commit/4fe5feee2394a0f87efede5e3470780641eb7822))
* trim a goal condition before measuring it ([403ea7d](https://github.com/ExaDev/agent-shim/commit/403ea7d482c138b61536f374a615ac4ffe57fb2a))
* wait for the transcript row that confirms a supervised goal change ([b6b74ef](https://github.com/ExaDev/agent-shim/commit/b6b74ef0b3736e6d10e4672ec3992d2ab14abc9d))

### Documentation

* key the goal verbs' matrix on door mode and state the grant's limits ([b392588](https://github.com/ExaDev/agent-shim/commit/b39258898755fb38981e4c34e2970c0be2632ee8))
* list the goal and compaction exports, supervised route only ([e8c233b](https://github.com/ExaDev/agent-shim/commit/e8c233b3e174b4a2312d23485108793285ab508b))
* record inbound platform rewriting as a rejected option ([fa0861b](https://github.com/ExaDev/agent-shim/commit/fa0861b695536798ee9861b5477c4cff4c961ac4))
* record what the isolated lab verified for goal and compaction control ([35b54bd](https://github.com/ExaDev/agent-shim/commit/35b54bd35817c0e623c86caa3f20012c0f192a56))
* say what the bridge-row join and the loader guard rest on ([203632d](https://github.com/ExaDev/agent-shim/commit/203632df78338726692b91eaf608e29a4c4554dd))
* state that self-hosted answers are matched by order, not identity ([8d7b59a](https://github.com/ExaDev/agent-shim/commit/8d7b59aba7a5a7ec3c063c9df3354c1839826c41))

### Tests

* add a plain-text driver to the rig's mock provider ([b93354b](https://github.com/ExaDev/agent-shim/commit/b93354bd1582596ecf1342f4f3fed3fda73399e7))
* guard a session born from a client write against its platform ([7041aa1](https://github.com/ExaDev/agent-shim/commit/7041aa1f71385fb81401fd209f868d284e974669))
* guard the control plugin against Claude Code's loader constraint ([d6b6c8d](https://github.com/ExaDev/agent-shim/commit/d6b6c8d366b1728be15543d0b4c69348fce1daf4))
* name the directives grant in the session-events MCP case ([6e26b97](https://github.com/ExaDev/agent-shim/commit/6e26b9724c91482587d1098b02de17367c5e66fe))

## [11.89.1](https://github.com/ExaDev/agent-shim/compare/v11.89.0...v11.89.1) (2026-11-07)

### Bug Fixes

* **usage:** rank a pool member known to bill by use as pay-per-use before any usage is recorded ([1c72447](https://github.com/ExaDev/agent-shim/commit/1c7244781f2e73788dbcdeb0272bb3cf5e6c8193))

## [11.89.0](https://github.com/ExaDev/agent-shim/compare/v11.88.1...v11.89.0) (2026-11-07)

### Features

* **frontdoor:** attribute header-less Remote Control calls to their launch's identity ([e135197](https://github.com/ExaDev/agent-shim/commit/e1351975bab6c40d24fe34c5fe6c2b5774efadbf))
* **frontdoor:** report name, pid, working directory, model and identity in rc status ([e043d08](https://github.com/ExaDev/agent-shim/commit/e043d089d42941a4eb93f34597b688d0a9acb915)), closes [#721](https://github.com/ExaDev/agent-shim/issues/721)

### Bug Fixes

* **frontdoor:** keep rc status working when an identity or registry entry is unreadable ([397b2aa](https://github.com/ExaDev/agent-shim/commit/397b2aa1565851db9fca059cd7a36895df249fc7))
* **index:** list the session registry reader in the library surface ([6a625ef](https://github.com/ExaDev/agent-shim/commit/6a625efca77c33cd692fc6bb141f3a9826cb3053))

## [11.88.1](https://github.com/ExaDev/agent-shim/compare/v11.88.0...v11.88.1) (2026-11-07)

### Bug Fixes

* drop a provider's own bypass list and leave the person's empty values alone ([b2033a3](https://github.com/ExaDev/agent-shim/commit/b2033a32efd14ff8c2127a3253714742c24c0446))
* drop what a parent launcher injected from a nested launch ([24a7e88](https://github.com/ExaDev/agent-shim/commit/24a7e88809e07c5ba7482b83cece7a37b14cbc25))
* judge the ambient-credential guard in check and doctor as a launch does ([d8809cd](https://github.com/ExaDev/agent-shim/commit/d8809cd592c93077ea5e0f1b29108835f601d580))
* let an identity named on the command line outrank an inherited CLAUDE_CONFIG_DIR ([b18a715](https://github.com/ExaDev/agent-shim/commit/b18a715870d037c53efd77ff37920c5c7d50ec0a))
* make check say whether a launch would take the escape hatch ([f3ed9be](https://github.com/ExaDev/agent-shim/commit/f3ed9be48a99c39e7918947c4a05b5144e1b72f4))
* record exactly what a launcher injects, and nothing it withheld ([ffef2a9](https://github.com/ExaDev/agent-shim/commit/ffef2a9df69edfcb4c2de2e79a8198515e8aa233))
* say an overridden CLAUDE_CONFIG_DIR once per supervised launch ([a68e908](https://github.com/ExaDev/agent-shim/commit/a68e908472387679318345e0e21b843ede0fd1ad))
* stop filtering CLAUDE_CONFIG_DIR out of headless identity launches ([4b853a0](https://github.com/ExaDev/agent-shim/commit/4b853a0ce9398a9e4bf4431974614032337c28e6))
* tell doctor's warning about a bare launch how to avoid the refusal ([b06e923](https://github.com/ExaDev/agent-shim/commit/b06e92348094dc59256791b92e4eea2fe23b9783))
* warn in doctor that a bare launch is refused for an injected credential ([dd29957](https://github.com/ExaDev/agent-shim/commit/dd299575a9db0cab747a4eb5229f9dff210977fe))

### Code Refactoring

* compare the superseded directory through the filesystem port ([980d344](https://github.com/ExaDev/agent-shim/commit/980d34471953c95ccc99b3214833faf5681526ee))

### Documentation

* correct what LaunchDecision.configDirEscapeHatch reports ([93553c4](https://github.com/ExaDev/agent-shim/commit/93553c43c04d823b499adedf25ae0c62dbd509f4))
* say a launch in its own identity's directory is otherwise a normal launch ([b651338](https://github.com/ExaDev/agent-shim/commit/b651338885a454dc31e8927d097834abaca0c150))
* state what the injection marker holds and how large it can grow ([9ffde1f](https://github.com/ExaDev/agent-shim/commit/9ffde1f076d8e07769d0a6073b5428645bc6078a))

### Tests

* cover the escape hatch against a command-line identity ([edcba61](https://github.com/ExaDev/agent-shim/commit/edcba611c27b77a34c79d5dc53eda294249faadf))
* pin the escape-hatch and env-sourced credential cases of a nested launch ([c6878d9](https://github.com/ExaDev/agent-shim/commit/c6878d9f5e96475a53d323c904458cff2a5469de))

## [11.88.0](https://github.com/ExaDev/agent-shim/compare/v11.87.5...v11.88.0) (2026-11-07)

### Features

* **cli:** add frontdoor rc events to follow every observed session ([9efa9df](https://github.com/ExaDev/agent-shim/commit/9efa9dfb78f6e79821f0a0f06b7453e0efd57c39)), references [#724](https://github.com/ExaDev/agent-shim/issues/724)
* **frontdoor:** record Remote Control session transitions in one cursor log ([18b7d80](https://github.com/ExaDev/agent-shim/commit/18b7d8027fa5aec7ee6bfaa1da7a11c3faff0cb9)), references [#724](https://github.com/ExaDev/agent-shim/issues/724)
* **frontdoor:** serve every Remote Control session's transitions as one stream ([13e1d44](https://github.com/ExaDev/agent-shim/commit/13e1d446705a70d2562c06cec67094e215400649)), references [#724](https://github.com/ExaDev/agent-shim/issues/724)

### Bug Fixes

* **cli:** name the last cursor when frontdoor rc events stops ([09dfa66](https://github.com/ExaDev/agent-shim/commit/09dfa663200b0c223a7a2ea521891ffaef75d5b7)), references [#724](https://github.com/ExaDev/agent-shim/issues/724)
* **cli:** name the resume cursor when Ctrl-C leaves frontdoor rc events ([fd64631](https://github.com/ExaDev/agent-shim/commit/fd646316e3720e929e7a41f547d43c4ec811d219)), references [#724](https://github.com/ExaDev/agent-shim/issues/724)
* **frontdoor:** birth a Remote Control session once, on an accepted call ([6edc5b0](https://github.com/ExaDev/agent-shim/commit/6edc5b0b82e09e28fcb9f092ae83d4c954740090)), references [#724](https://github.com/ExaDev/agent-shim/issues/724)
* **frontdoor:** bound the session event log by bytes, field by field ([246ad34](https://github.com/ExaDev/agent-shim/commit/246ad342576cead9435aed0bc703e8a2eec8a061)), references [#724](https://github.com/ExaDev/agent-shim/issues/724)
* **frontdoor:** cap a session events page at one consumer buffer ([7b48fc9](https://github.com/ExaDev/agent-shim/commit/7b48fc9be5b2ea6196f780e76090ea45bbc48abb)), references [#724](https://github.com/ExaDev/agent-shim/issues/724)
* **frontdoor:** copy every stored session event field, cut or not ([f1bbd87](https://github.com/ExaDev/agent-shim/commit/f1bbd87e22c6bbd7a640e516be74aa5da2cf0f7c)), references [#724](https://github.com/ExaDev/agent-shim/issues/724)
* **frontdoor:** cut session event fields on a code point boundary ([4be1a20](https://github.com/ExaDev/agent-shim/commit/4be1a2005a14530aea3f4bb91c2d8976bcafd498)), references [#724](https://github.com/ExaDev/agent-shim/issues/724)
* **frontdoor:** default and cap the session events page size ([f8212df](https://github.com/ExaDev/agent-shim/commit/f8212dfd1803541303f522fcfc3c0fbec980f14e)), references [#724](https://github.com/ExaDev/agent-shim/issues/724)
* **frontdoor:** deliver session events appended just before the log closed ([7338724](https://github.com/ExaDev/agent-shim/commit/73387245e2470d5631d0e85c11530c38d46bceef)), references [#724](https://github.com/ExaDev/agent-shim/issues/724)
* **frontdoor:** end session events followers when the door retires ([7e04d2f](https://github.com/ExaDev/agent-shim/commit/7e04d2fc9c479d8ac7be143e98c803b7f93d1144)), references [#724](https://github.com/ExaDev/agent-shim/issues/724)
* **frontdoor:** fix a session events follower's start when it is created ([0cefc9e](https://github.com/ExaDev/agent-shim/commit/0cefc9e3b7358350de0e232e12dda80bddb43b62)), references [#724](https://github.com/ExaDev/agent-shim/issues/724)
* **frontdoor:** name the head on every session events page ([ba5be75](https://github.com/ExaDev/agent-shim/commit/ba5be75828076fff2e9db6e0e4ff5b8321d8066c)), references [#724](https://github.com/ExaDev/agent-shim/issues/724)
* **frontdoor:** never re-birth a control request already retired ([b22083c](https://github.com/ExaDev/agent-shim/commit/b22083c4018f4c40fc6492527e2cb4b4b9c5b5ee)), references [#724](https://github.com/ExaDev/agent-shim/issues/724)
* **frontdoor:** remove a session events follower's abort listener when it ends ([a1e2d1f](https://github.com/ExaDev/agent-shim/commit/a1e2d1f4b9f7e13ea81215f0d0564ef8b4532489)), references [#724](https://github.com/ExaDev/agent-shim/issues/724)
* **frontdoor:** store each cut session event field in its own string ([1a89c9e](https://github.com/ExaDev/agent-shim/commit/1a89c9e0ba1ed0b2369829f217bf53be9a2fb195)), references [#724](https://github.com/ExaDev/agent-shim/issues/724)

### Code Refactoring

* **frontdoor:** read the longest session event kind off its schema ([48bc621](https://github.com/ExaDev/agent-shim/commit/48bc6213e7e1363067ce072e5d2eb9f48c6b5f53)), references [#724](https://github.com/ExaDev/agent-shim/issues/724)

### Documentation

* describe the Remote Control session event stream ([1d44e02](https://github.com/ExaDev/agent-shim/commit/1d44e0227637c6cf18a33786f4177378b0e1c1e3)), references [#724](https://github.com/ExaDev/agent-shim/issues/724)
* state per backend what covers each session event ([b4dbb60](https://github.com/ExaDev/agent-shim/commit/b4dbb60390e88852ebc2809ee0912245887bd202)), references [#724](https://github.com/ExaDev/agent-shim/issues/724)
* state which Remote Control sessions the session event stream covers ([2b12043](https://github.com/ExaDev/agent-shim/commit/2b1204384b4e76151ad33c6fde5f51a07aba52a8)), references [#724](https://github.com/ExaDev/agent-shim/issues/724)

### Tests

* **frontdoor:** follow the session events of both Remote Control backends ([29e6008](https://github.com/ExaDev/agent-shim/commit/29e600833e344894f550cdff4349e368998880f1)), references [#724](https://github.com/ExaDev/agent-shim/issues/724)
* **frontdoor:** give each session events API case its own log ([3e953dc](https://github.com/ExaDev/agent-shim/commit/3e953dcccd9d2a2737559091b0e2a71f3288157b)), references [#724](https://github.com/ExaDev/agent-shim/issues/724)

## [11.87.5](https://github.com/ExaDev/agent-shim/compare/v11.87.4...v11.87.5) (2026-11-07)

### Bug Fixes

* **supervise:** watch only the supervised session's own state and transcript files ([af611a8](https://github.com/ExaDev/agent-shim/commit/af611a8c3b95ba17fb8768236e3718365dfad3c1)), closes [#729](https://github.com/ExaDev/agent-shim/issues/729)

## [11.87.4](https://github.com/ExaDev/agent-shim/compare/v11.87.3...v11.87.4) (2026-11-07)

### Bug Fixes

* attribute quota moves to their upstream route ([7b95cff](https://github.com/ExaDev/agent-shim/commit/7b95cff70d82532f96adc39475d58eeb51f01ca6))
* retry failed destination compaction ([54f197c](https://github.com/ExaDev/agent-shim/commit/54f197c0cb75c78b0be2a8eef099fa97219f52dd))

## [11.87.3](https://github.com/ExaDev/agent-shim/compare/v11.87.2...v11.87.3) (2026-11-07)

### Bug Fixes

* classify unknown entries during configuration ([cab34c4](https://github.com/ExaDev/agent-shim/commit/cab34c4b6dcf4196203c4d847ea21b3b7910b898))
* compact supervised sessions in process ([629b37a](https://github.com/ExaDev/agent-shim/commit/629b37a6283f2e2ec6af6c3a5c847e7316d76dcf))
* recover hook guard after process ID reuse ([e60a1ef](https://github.com/ExaDev/agent-shim/commit/e60a1efb5165bebfcb7fdc4b3dd0cff4077ae51a))
* track the current supervised conversation ([dc7a39f](https://github.com/ExaDev/agent-shim/commit/dc7a39fcbc5db2fb642cc0e253792f5d4a5b380d))

## [11.87.2](https://github.com/ExaDev/agent-shim/compare/v11.87.1...v11.87.2) (2026-11-06)

### Bug Fixes

* follow references in rejected schema paths ([8eaf25f](https://github.com/ExaDev/agent-shim/commit/8eaf25f129504982215b18b162e18a9a2be188e4))
* handle repeated recursive schema paths ([56bdacc](https://github.com/ExaDev/agent-shim/commit/56bdaccbf5c826d8fc6f6b546765c452c9b21be9))

## [11.87.1](https://github.com/ExaDev/agent-shim/compare/v11.87.0...v11.87.1) (2026-11-06)

### Bug Fixes

* refresh expired agy credentials ([e74c88f](https://github.com/ExaDev/agent-shim/commit/e74c88fac75eeb14ff176d14a46cd1dd53f6c616))

## [11.87.0](https://github.com/ExaDev/agent-shim/compare/v11.86.5...v11.87.0) (2026-11-06)

### Features

* **codex:** launch native CLI with isolated identities ([0b4617d](https://github.com/ExaDev/agent-shim/commit/0b4617de7a4c27f5e8a156d36146e4576cf87c00)), closes [#149](https://github.com/ExaDev/agent-shim/issues/149)

## [11.86.5](https://github.com/ExaDev/agent-shim/compare/v11.86.4...v11.86.5) (2026-11-06)

### Bug Fixes

* **antigravity:** retry rejected recursive tool schemas ([dd7a43f](https://github.com/ExaDev/agent-shim/commit/dd7a43ff8f24c2772bac163317ed68dd5a03611b)), closes [#713](https://github.com/ExaDev/agent-shim/issues/713)

## [11.86.4](https://github.com/ExaDev/agent-shim/compare/v11.86.3...v11.86.4) (2026-11-05)

### Bug Fixes

* **statusline:** scope quota to the selected provider ([4d3b509](https://github.com/ExaDev/agent-shim/commit/4d3b5097db67aabb292978b40c237a27727d329c))

### Documentation

* **statusline:** describe selected provider precedence ([bb23932](https://github.com/ExaDev/agent-shim/commit/bb23932cc938fb7031ff79c38d4040b83dfee13d))

## [11.86.3](https://github.com/ExaDev/agent-shim/compare/v11.86.2...v11.86.3) (2026-11-05)

### Bug Fixes

* relay Codex context limit errors ([9bef168](https://github.com/ExaDev/agent-shim/commit/9bef16863109dd65ec9bd7b7390af0e92b1faad7))

## [11.86.2](https://github.com/ExaDev/agent-shim/compare/v11.86.1...v11.86.2) (2026-11-05)

### Bug Fixes

* translate Codex native web searches ([13df73e](https://github.com/ExaDev/agent-shim/commit/13df73eac1b01fdfb300a975b71f97e8cca5c665))

## [11.86.1](https://github.com/ExaDev/agent-shim/compare/v11.86.0...v11.86.1) (2026-11-05)

### Bug Fixes

* preserve Codex structured output schemas ([3c08165](https://github.com/ExaDev/agent-shim/commit/3c08165c2380fbe40477a96e50ba75c31de1f61f))

## [11.86.0](https://github.com/ExaDev/agent-shim/compare/v11.85.0...v11.86.0) (2026-11-05)

### Features

* decouple identity names from storage ids ([7430912](https://github.com/ExaDev/agent-shim/commit/7430912dc4dab8af0cb06c28efa8ba8689a5bd81))

## [11.85.0](https://github.com/ExaDev/agent-shim/compare/v11.84.1...v11.85.0) (2026-11-05)

### Features

* configure model picker label spacing ([03faa96](https://github.com/ExaDev/agent-shim/commit/03faa962528b9d7c22f8b4617e2a4b28128be9b4))

## [11.84.1](https://github.com/ExaDev/agent-shim/compare/v11.84.0...v11.84.1) (2026-11-05)

### Bug Fixes

* resolve mise shims in doctor path checks ([82e5343](https://github.com/ExaDev/agent-shim/commit/82e534379285ee47b7ad9a6f3132171c89b873ef))
* restrict doctor to the installed mise executable ([8d1e2d9](https://github.com/ExaDev/agent-shim/commit/8d1e2d92a593e4b1d543ba1c617bd99d07b66c65))

## [11.84.0](https://github.com/ExaDev/agent-shim/compare/v11.83.8...v11.84.0) (2026-11-04)

### Features

* discover models for the serving Codex account ([b89c3a9](https://github.com/ExaDev/agent-shim/commit/b89c3a9a9fb10d187c21d9337adecb79c8177135))

### Bug Fixes

* allow catalogue refresh child startup grace ([359bb48](https://github.com/ExaDev/agent-shim/commit/359bb480945f3f4b77a8a6be2f756bb74151b50f))
* authenticate the successor before selecting its catalogue ([105e8d0](https://github.com/ExaDev/agent-shim/commit/105e8d0c2bdb806c9adcaaf18f9c00ebde3c71cb))
* recheck a door replaced before catalogue readiness ([b25e3e9](https://github.com/ExaDev/agent-shim/commit/b25e3e92b09517b05a107aced81b082d2812858c))

### Tests

* verify catalogue control authentication ([a7d0313](https://github.com/ExaDev/agent-shim/commit/a7d03134ed5e69cbbff07ef37a5fa96d12adc6d0))

## [11.83.8](https://github.com/ExaDev/agent-shim/compare/v11.83.7...v11.83.8) (2026-11-04)

### Bug Fixes

* **statusline:** leave routed quota unknown until recorded ([2e09969](https://github.com/ExaDev/agent-shim/commit/2e09969155135ec4e33e04ba26b94b40f245d99f))

## [11.83.7](https://github.com/ExaDev/agent-shim/compare/v11.83.6...v11.83.7) (2026-11-04)

### Bug Fixes

* **antigravity:** parse the last line of the backend's stream when no newline follows it ([3b26976](https://github.com/ExaDev/agent-shim/commit/3b269761238971c27ab237d9365ee3440d0ec703))

## [11.83.6](https://github.com/ExaDev/agent-shim/compare/v11.83.5...v11.83.6) (2026-11-04)

### Bug Fixes

* **antigravity:** fall back to Gemini buckets for Argon when its weekly bucket is absent ([b71f87d](https://github.com/ExaDev/agent-shim/commit/b71f87df750b2bc68d1d7bc6fca63ab729c99269))
* **antigravity:** leave a model the backend refuses as spent until its allowance lifts ([60f827d](https://github.com/ExaDev/agent-shim/commit/60f827d3b5895aec118f57e4058b9a295ea37e5a))
* **statusline:** scope routed sessions to the target provider and treat expired buckets as zero ([5687373](https://github.com/ExaDev/agent-shim/commit/5687373795d3fbbcd9ffabec3670898213e78479))
* **usage:** give the Gemini 4 Argon weekly bucket its seven-day period ([85f1236](https://github.com/ExaDev/agent-shim/commit/85f1236b7a7e1153cd13b9e7ec6e55608adae32c))

### Reverts

* drop the Gemini bucket fallback for Argon ([1bccd9e](https://github.com/ExaDev/agent-shim/commit/1bccd9e9b4f370349d4ba4b24d881430e453d8e1))

## [11.83.5](https://github.com/ExaDev/agent-shim/compare/v11.83.4...v11.83.5) (2026-11-03)

### Bug Fixes

* **frontdoor:** count a listener's start-up probe budget in processor time ([c3772e4](https://github.com/ExaDev/agent-shim/commit/c3772e4d4d8ecf641622f43c58649946921139b5)), references [#697](https://github.com/ExaDev/agent-shim/issues/697)
* **frontdoor:** start the next respawn generation when a replacement fails to start ([e6c4483](https://github.com/ExaDev/agent-shim/commit/e6c4483baa191a511891cd70c4f67a73e1e1d6e5)), closes [#697](https://github.com/ExaDev/agent-shim/issues/697)

## [11.83.4](https://github.com/ExaDev/agent-shim/compare/v11.83.3...v11.83.4) (2026-11-03)

### Documentation

* **readme:** point at the full command list instead of repeating it ([69b6dd6](https://github.com/ExaDev/agent-shim/commit/69b6dd68236d09dfa34979471863989e0ae2a27f))

## [11.83.3](https://github.com/ExaDev/agent-shim/compare/v11.83.2...v11.83.3) (2026-11-03)

### Bug Fixes

* **headroom:** pin the default install source to the bounded-header fork commit ([649b876](https://github.com/ExaDev/agent-shim/commit/649b8761570dfc7b1305773963cd4d17a58fd37b))

## [11.83.2](https://github.com/ExaDev/agent-shim/compare/v11.83.1...v11.83.2) (2026-11-03)

### Bug Fixes

* **frontdoor:** say a response the hop cannot read is unreadable, not unreachable ([da59363](https://github.com/ExaDev/agent-shim/commit/da59363e59dbf942e189cc762e67a017f705a2bb))

### Continuous Integration

* run the test suite on macOS ([c7e4d1d](https://github.com/ExaDev/agent-shim/commit/c7e4d1d6858eaa034f3028d29d6456f6ddb5d6fc))

## [11.83.1](https://github.com/ExaDev/agent-shim/compare/v11.83.0...v11.83.1) (2026-11-02)

### Bug Fixes

* **usage:** read a day's segments without spreading records into push ([8ccff4d](https://github.com/ExaDev/agent-shim/commit/8ccff4d7c158cc174888ce6612da419e30d712a9))

## [11.83.0](https://github.com/ExaDev/agent-shim/compare/v11.82.0...v11.83.0) (2026-11-02)

### Features

* add identity rename ([3a6a9af](https://github.com/ExaDev/agent-shim/commit/3a6a9af3dbc02885b61c057d5c66d900a28705b9))
* copy a Claude Code Keychain login without exposing it ([641db3c](https://github.com/ExaDev/agent-shim/commit/641db3c1392ab04727df65663c54e9f353a72d24))
* **doctor:** report an identity rename that was left unfinished ([0c12611](https://github.com/ExaDev/agent-shim/commit/0c12611c5c4f339558c0163ed096e4080813ecbe))
* find the processes running against an identity directory ([c50d61e](https://github.com/ExaDev/agent-shim/commit/c50d61e7e83963e16e71b02037c80d8bab0f0dd2))
* **identity-rename:** journal an unfinished rename ([7d13082](https://github.com/ExaDev/agent-shim/commit/7d13082d43a721ccfad83188d22fecf84b8f3e3c))
* **identity:** let identity add keep a Keychain login on purpose with --keep-keychain-login ([9b182b4](https://github.com/ExaDev/agent-shim/commit/9b182b40e738e1dee9202947b34d6f90db30660c))
* **ports:** let a run port feed standard input and read large output ([49440cd](https://github.com/ExaDev/agent-shim/commit/49440cdcc96c3a2fd3382ccf911fb21a8f2ec90f))

### Bug Fixes

* **check:** report a provider file that is not JSON instead of aborting ([3d8b422](https://github.com/ExaDev/agent-shim/commit/3d8b422538bc057c29af260cf35308fa7aa2bfcf))
* **config:** report a file cosmiconfig cannot parse without any of its text ([b5fb797](https://github.com/ExaDev/agent-shim/commit/b5fb7979e0754636011ee117efc746c8c2ee12da))
* **config:** report a stored file that is not JSON without any of its text ([f2bc3a8](https://github.com/ExaDev/agent-shim/commit/f2bc3a8936e33f21f5d20ef03a58311a1b9ab72e))
* **doctor:** count a name as an identity only when it has an identity.json ([13de545](https://github.com/ExaDev/agent-shim/commit/13de545cdad9eab140f6f05f549cc61346932eb7))
* **doctor:** offer to discard an unfinished rename that nothing can finish ([6b33306](https://github.com/ExaDev/agent-shim/commit/6b33306d1ebbcba8345a7721b5f983ff24ad4d35))
* **frontdoor:** bound the door's Keychain lookup with a limit of its own ([9606d3d](https://github.com/ExaDev/agent-shim/commit/9606d3d811289511dfe7d3da0779410e2436f75e))
* **frontdoor:** refuse as unavailable, not as a conflict, when the Keychain cannot be asked ([a344cb3](https://github.com/ExaDev/agent-shim/commit/a344cb34026f6b414cd060835e1acd34be13878e))
* **frontdoor:** refuse config.identity.add over a Keychain login left behind ([2b145ac](https://github.com/ExaDev/agent-shim/commit/2b145ac35f66991e7696c786b9b475bd68a583a5))
* **identity-rename:** check both names before --discard-journal takes a lock ([2e90fec](https://github.com/ExaDev/agent-shim/commit/2e90fecd8184a3c12aaacd63c0cd4a5fbac83aad))
* **identity-rename:** copy a Keychain login's exact bytes and keep the tool's text out of errors ([24373d5](https://github.com/ExaDev/agent-shim/commit/24373d500f8cae75ede6cdd86e676fff5e82f4e7))
* **identity-rename:** describe the journal as begun or done and a rollback as clearing marks ([f025ead](https://github.com/ExaDev/agent-shim/commit/f025ead41117bd79eca21728fa35ad73a22fb830))
* **identity-rename:** end with the signal's status when it killed the login read ([d5111b8](https://github.com/ExaDev/agent-shim/commit/d5111b851ae9088ecb690c527b8a3c38f6ea5b2c))
* **identity-rename:** finish a rename that was left unfinished ([2216731](https://github.com/ExaDev/agent-shim/commit/2216731a6cd5d1f61de3ce7a47ea81f02da723b1))
* **identity-rename:** flush the journal to disk on every save ([f4c7f1d](https://github.com/ExaDev/agent-shim/commit/f4c7f1d6c5c2f4c35d36fa6d72efea7c6d596449))
* **identity-rename:** keep a journal write failure apart from a step that could not be undone ([172f5f1](https://github.com/ExaDev/agent-shim/commit/172f5f18476e674ac548cb6c255793807ca5fea9))
* **identity-rename:** keep an earlier run's done marks when a run finishing it fails ([900f0db](https://github.com/ExaDev/agent-shim/commit/900f0db53e1fa7089c6e7765ef2183f8ec725811))
* **identity-rename:** keep an unrun step unmarked and report journal write failures ([a12f2d7](https://github.com/ExaDev/agent-shim/commit/a12f2d7e431656dc225a7be0bd21bb566895bff8))
* **identity-rename:** keep the resync locks alive while the rename works ([5243c5b](https://github.com/ExaDev/agent-shim/commit/5243c5bb0920dcde32a36bb3621187291ab4d047))
* **identity-rename:** let --discard-journal drop the record of a rename that was rolled back ([c48490b](https://github.com/ExaDev/agent-shim/commit/c48490b25a4cc9042485ea0b4d1d7b92150c1f39))
* **identity-rename:** match an identity's farm entries whole, not by prefix ([6935178](https://github.com/ExaDev/agent-shim/commit/6935178a931d871ae18dc724251e40fec63e0184))
* **identity-rename:** re-point credential file sources held by other identities and providers ([eb1094d](https://github.com/ExaDev/agent-shim/commit/eb1094dcd55ca642061f625f64bd28d88d90248d))
* **identity-rename:** re-point keychain sources and tell the person which others it cannot ([2c11b80](https://github.com/ExaDev/agent-shim/commit/2c11b802c1085f21c1768597f07de78276a73511))
* **identity-rename:** read the usage snapshot while planning ([63c3237](https://github.com/ExaDev/agent-shim/commit/63c32372cb4d033e3b531fcb3d71c9e6d25a2d1d))
* **identity-rename:** read what can wait on a person before taking the resync locks ([97438dc](https://github.com/ExaDev/agent-shim/commit/97438dc44302b5d373d3c9252a1f332e9e301cef))
* **identity-rename:** recognise $HOME and real-path spellings of a moved path ([9c89f35](https://github.com/ExaDev/agent-shim/commit/9c89f35036c4d4b1f760a725e52782f0fa7ab3c3))
* **identity-rename:** record a step as begun before it runs, so a killed run is never read as clean ([be73ad7](https://github.com/ExaDev/agent-shim/commit/be73ad772407827e82dacc2131611501d1ade4f6))
* **identity-rename:** record only the steps still applied when a rollback ends ([ad1564c](https://github.com/ExaDev/agent-shim/commit/ad1564c9c391a70b3c6cc1a0947a84ff35072a9f))
* **identity-rename:** record the providers directory as rewritten ([be60c58](https://github.com/ExaDev/agent-shim/commit/be60c58b995d033ca4adfb624340d041cce548dc))
* **identity-rename:** refuse a rename while an identity cannot be reached ([513d4a9](https://github.com/ExaDev/agent-shim/commit/513d4a9a1c8151c0b8363440cfaa026be164a3d1))
* **identity-rename:** refuse add and remove on a held name and let a stuck journal be discarded ([58833d7](https://github.com/ExaDev/agent-shim/commit/58833d79b163c7dfdbf432b1498a4effb3159b4a))
* **identity-rename:** refuse on a same-user process whose environment cannot be read ([78a29be](https://github.com/ExaDev/agent-shim/commit/78a29be68bbdbc38fcd3ebbd9b9b2adf3c6d51ce))
* **identity-rename:** remove the journal when its first save fails after the file landed ([765a310](https://github.com/ExaDev/agent-shim/commit/765a310f63f8b462e27127df0875d6dadec2b90b))
* **identity-rename:** report a journal that cannot be removed beside the failure, not instead of it ([b036d8e](https://github.com/ExaDev/agent-shim/commit/b036d8ed87bb35fc73721c11bb3e1d8a022ae213))
* **identity-rename:** require the begun mark on every journal step ([be8b83c](https://github.com/ExaDev/agent-shim/commit/be8b83c6bc7b5b1b44ee5248c8dec34027ac534d))
* **identity-rename:** roll back on SIGHUP as well as SIGINT and SIGTERM ([2b7892b](https://github.com/ExaDev/agent-shim/commit/2b7892b41193fdef16e72c7326ac79d95d921366))
* **identity-rename:** roll back when the process is told to stop ([db7045a](https://github.com/ExaDev/agent-shim/commit/db7045afb9cdafa7c0b95f20e4083a41a7598e56))
* **identity-rename:** say a case-only rename is one directory instead of already existing ([9197176](https://github.com/ExaDev/agent-shim/commit/91971764b3b1c88a590431fb6531de5094bc47b0))
* **identity-rename:** say exactly what --discard-journal checks wherever it is described ([28264e8](https://github.com/ExaDev/agent-shim/commit/28264e8c2f56c4b15a3460489e9bbbf9bd8768d1))
* **identity-rename:** say in the rename help what refuses it and how it is finished ([a242283](https://github.com/ExaDev/agent-shim/commit/a242283a1bc951fad509209edaa065f9a93c744f))
* **identity-rename:** say what a rollback left when the run was finishing an earlier rename ([874445c](https://github.com/ExaDev/agent-shim/commit/874445cb8afefb07e9fdef5c380b21e292c496de))
* **identity-rename:** say what is true when a login is too large to copy ([71f22f9](https://github.com/ExaDev/agent-shim/commit/71f22f96b21aea70fcd377fcbf136dfa2e54c149))
* **identity-rename:** take the two resync locks in name order ([7be9fa1](https://github.com/ExaDev/agent-shim/commit/7be9fa146a8f31695230b8298452e4981d707044))
* **identity-rename:** tell an unfinishable rename's reader to discard it, not to finish it ([22a5ba9](https://github.com/ExaDev/agent-shim/commit/22a5ba93b69acc8ce1e14a3c611d51267e67c0b8))
* **identity-rename:** tell the person the current window's usage records keep the old name ([34bd802](https://github.com/ExaDev/agent-shim/commit/34bd802cba86aad166f76cad90ceb5aaf4b1eb60))
* **identity-rename:** treat the moved login's service as a moved name in credential sources ([38301dd](https://github.com/ExaDev/agent-shim/commit/38301dd1e23556e61da288583c2a3773b1015393))
* **identity:** leave a symlink that cannot be followed out of the listing and report it ([964b41d](https://github.com/ExaDev/agent-shim/commit/964b41dd41595f50a2d2ac8aacf8fe46ccab9ffe))
* **identity:** list an identity whose directory is a symlink to a directory ([e37eb61](https://github.com/ExaDev/agent-shim/commit/e37eb617cd638dc1d53bf3cd5edfdb19c78ea9be))
* **identity:** refuse a leftover Keychain login before offering to create the identity ([df18609](https://github.com/ExaDev/agent-shim/commit/df18609b98c811cfd1404bd506b60df4bcbbcd6b))
* **identity:** refuse add and remove for another spelling of a name a rename holds ([12f6b9d](https://github.com/ExaDev/agent-shim/commit/12f6b9df80a6cfc01da3395befdb3f71a24c6736))
* **identity:** refuse to create an identity over a Keychain login left behind ([c24f9ae](https://github.com/ExaDev/agent-shim/commit/c24f9ae679519b75d095d34828969d65f7a459d7))
* **identity:** report an identity.json that is not JSON without any of its text ([37ee136](https://github.com/ExaDev/agent-shim/commit/37ee136142cc631fecb085ddb7a03745ce94eae6))
* **identity:** single-quote the printed Keychain delete command ([3ad4985](https://github.com/ExaDev/agent-shim/commit/3ad498552354430d4d207263373cc9722c8299aa))
* **identity:** stop recommending --keep-keychain-login where it shares a login ([8a651d1](https://github.com/ExaDev/agent-shim/commit/8a651d18a1384d2076f41b2d7bf9a351933893b9))
* **identity:** treat a directory nobody can enter as unreachable, not as an identity ([2d2f015](https://github.com/ExaDev/agent-shim/commit/2d2f015400a73e499b333d90bcfd1c79e7278a39))
* **launcher:** record a launch until its child exits so a rename can see it ([1bc5594](https://github.com/ExaDev/agent-shim/commit/1bc5594c89fbbefc55f5fa7c9cc49e1cbde3e7a1))
* **launcher:** refuse to resync an identity that was renamed or removed while the launch waited ([a982344](https://github.com/ExaDev/agent-shim/commit/a9823449dccbbe48d5c46ffc2cb56a651ae598d9))
* **launcher:** replace a refreshed lock whole and distrust one empty read ([8af5479](https://github.com/ExaDev/agent-shim/commit/8af547983b683fe4084e14ea8233cf6ab98dae99))
* **providers:** report a provider file that is not JSON instead of aborting every command ([354b96e](https://github.com/ExaDev/agent-shim/commit/354b96e6a04a2610413aca70eba53da173fa9760))

### Code Refactoring

* **frontdoor:** build the door's Keychain probe in one tested function ([85ac254](https://github.com/ExaDev/agent-shim/commit/85ac2546cd956c840313106a5ad5915dd7681722))
* **identity-rename:** move the credential-source helpers into their own module ([ed93163](https://github.com/ExaDev/agent-shim/commit/ed931634968e66ce111fde26eaf2ebf2c262de66))
* walk a models block's refs through one shared mapper ([834c3a9](https://github.com/ExaDev/agent-shim/commit/834c3a97bceedcc9d5888d53e0e698a5d042ff3c))

### Documentation

* describe the test isolation and launcher notes without naming a person ([fdd0832](https://github.com/ExaDev/agent-shim/commit/fdd083288ecc95af5cf08c07cd644d1c61aaa17d))
* describe what identity rename checks, keeps and resumes ([1b62065](https://github.com/ExaDev/agent-shim/commit/1b62065045dc6b45926a20f645316353488c2704))
* **frontdoor:** describe the Keychain lookup as the subcommand without -w ([b43b2e2](https://github.com/ExaDev/agent-shim/commit/b43b2e2300a221881149d021e4c7028833c1edba))
* **frontdoor:** list SERVICE_UNAVAILABLE among the door's configuration refusals ([63e65c5](https://github.com/ExaDev/agent-shim/commit/63e65c5afbb317497ee0be84bd027ffa34a5e0fb))
* **identity-rename:** cover cosmiconfig files, unreachable entries and a resumed run's rollback ([e42a3eb](https://github.com/ExaDev/agent-shim/commit/e42a3eb83cc96fa7613dfe28e522bb5e849b96fa))
* **identity-rename:** cover the door route, the keep flag and the directory flush ([6744a6f](https://github.com/ExaDev/agent-shim/commit/6744a6fada2af8c7f112c49b5515bcc1072f9880))
* **identity-rename:** cover the Keychain refusal, flushed journal and required begun mark ([28eda16](https://github.com/ExaDev/agent-shim/commit/28eda161407962e328c65e8001f63707cce3d90a))
* **identity-rename:** cover the login service, unreadable files, name checks and spellings ([dd81c65](https://github.com/ExaDev/agent-shim/commit/dd81c65d00806b4b7e226914bcfaeb83ca520573))
* **identity-rename:** describe a failed resumed run's journal and links that cannot be followed ([5c0c68b](https://github.com/ExaDev/agent-shim/commit/5c0c68bae1d8ffc3c4746966f63ac27dda410fdb))
* **identity-rename:** describe the discard flag, name guard, lock refresh and credential sources ([8e4e5b9](https://github.com/ExaDev/agent-shim/commit/8e4e5b95328889d934ab3b9a7e50404352153ecb))
* **identity-rename:** describe unreachable-identity refusals and discarding a rolled-back journal ([ab6803e](https://github.com/ExaDev/agent-shim/commit/ab6803ea4a5e584a48807fb2b95da6bb0327fc33))
* **identity-rename:** say the dry run checks only what needs no lock or secret ([fca1e82](https://github.com/ExaDev/agent-shim/commit/fca1e82d894e2e04fd515da8e25a8835499fa01e))
* **identity-rename:** state that only a login that fits one line is copied ([a334f34](https://github.com/ExaDev/agent-shim/commit/a334f349a8ea54eee354e23e100df13f4778a83c))
* **identity-rename:** state the discard rule, the begun mark and SIGHUP as the code has them ([3e50a4f](https://github.com/ExaDev/agent-shim/commit/3e50a4fb222cbaefc16e99a5cebfc679fcdf8475))
* **identity-rename:** state what the macOS process table cannot show ([754c3d6](https://github.com/ExaDev/agent-shim/commit/754c3d63fa598c19b6d2905cbaf3b7d5624a6435))
* **identity-rename:** state which spellings are recognised and what the listings and journal show ([9f84829](https://github.com/ExaDev/agent-shim/commit/9f848292a7462cab46135ef0b4d8e740f888d669))
* **identity:** document the add refusal, its flag and the retryable lookup failure ([ecd7ec8](https://github.com/ExaDev/agent-shim/commit/ecd7ec84283edaed3cec520e9f3910c845293077))
* **mcp:** name both errors a damaged permission file can throw ([20ab379](https://github.com/ExaDev/agent-shim/commit/20ab3798b5f69128ada627e6e1ecd9eff4d373e3))
* stop listing a missing-new-item case under the rename Keychain suite ([7b03b59](https://github.com/ExaDev/agent-shim/commit/7b03b59f6f015d6f57ca0272c196f4952024a773))
* **testing:** bring the entries for the rename and Keychain suites up to date ([803f60a](https://github.com/ExaDev/agent-shim/commit/803f60a94af58109db34b5543ab301b2204e1201))
* use a placeholder account in the Keychain credential example ([1189c83](https://github.com/ExaDev/agent-shim/commit/1189c831edb2503e0c09dbe998a51f0377fabe76))
* write the comments this branch touches without em-dashes ([3ff7af0](https://github.com/ExaDev/agent-shim/commit/3ff7af0a5be54cb82bf369e42e118882b8622fe1))

### Tests

* **identity-rename:** pin that an earlier run's begun step survives a resumed run's rollback ([b6c1bd8](https://github.com/ExaDev/agent-shim/commit/b6c1bd85be53000586953aab6723e853c5921d56))
* **identity-rename:** test the same-directory refusal with a symlink on every host ([bd4c9da](https://github.com/ExaDev/agent-shim/commit/bd4c9da49a58f106d2da3e06f9b320480a23a96a))
* **identity:** keep the symlinked-identity journal one with work applied ([a2360c1](https://github.com/ExaDev/agent-shim/commit/a2360c11a8815d558b78e34d94d335e8e5cec3f1))
* use a placeholder address in fixtures ([de5ddc9](https://github.com/ExaDev/agent-shim/commit/de5ddc96837d712af8d6b0de92e036419f134038))
* use neutral names for a provider fixture and in two comments ([04aad74](https://github.com/ExaDev/agent-shim/commit/04aad740fdfd640723776ddd57b47721be278208))
* use placeholder account names and home paths in fixtures ([77243a5](https://github.com/ExaDev/agent-shim/commit/77243a5947864a937666e546cd41ea20d05fadce))

## [11.82.0](https://github.com/ExaDev/agent-shim/compare/v11.81.0...v11.82.0) (2026-11-01)

### Features

* **doctor:** warn when a pool or job reads a window an identity does not receive ([bdcc543](https://github.com/ExaDev/agent-shim/commit/bdcc5438603433b53b7660d6f67e0ba43ed5e6f2))

### Bug Fixes

* **pools:** charge a resumed conversation's rewrite to every plan window a member has ([70926a8](https://github.com/ExaDev/agent-shim/commit/70926a876d2818e5de98ea96958d438049bd1764))
* **supervise:** compact before the limit against the tightest plan window ([d20a7f0](https://github.com/ExaDev/agent-shim/commit/d20a7f0260f458761f161b20e7cd4e94231e7a43)), closes [#680](https://github.com/ExaDev/agent-shim/issues/680)
* **window-keeper:** skip anchoring an account that has no five-hour window ([78e1766](https://github.com/ExaDev/agent-shim/commit/78e17666e19f38ad6e38cadf696969348a96b3c9))

## [11.81.0](https://github.com/ExaDev/agent-shim/compare/v11.80.0...v11.81.0) (2026-11-01)

### Features

* **identity:** let an identity carry a display label ([f4909a5](https://github.com/ExaDev/agent-shim/commit/f4909a580c652026f716c939c4592c82710f1c6c))

## [11.80.0](https://github.com/ExaDev/agent-shim/compare/v11.79.0...v11.80.0) (2026-11-01)

### Features

* **pool:** rank members that hold one login as a single candidate ([8d76106](https://github.com/ExaDev/agent-shim/commit/8d76106ac111d361cdcf95c1ef037321cb047c2f))
* **pool:** warn when a pool lists two members on one login ([0656fba](https://github.com/ExaDev/agent-shim/commit/0656fba5a82e4e90f9dce175d319756c11af7739))

### Documentation

* **pool:** describe ranking and warnings for members on one login ([9f8b76e](https://github.com/ExaDev/agent-shim/commit/9f8b76ea8f2020ae0f9c9d251aa12c7d97f8ba12))

## [11.79.0](https://github.com/ExaDev/agent-shim/compare/v11.78.0...v11.79.0) (2026-11-01)

### Features

* **launcher:** decide when a run asks which identity to use ([783b58c](https://github.com/ExaDev/agent-shim/commit/783b58c886b879218f96094101be52cf6c5d67e1))
* **launcher:** offer an identity picker when a run has a real choice ([22575de](https://github.com/ExaDev/agent-shim/commit/22575ded0293058833f73b8490ed429eafe3a382))

## [11.78.0](https://github.com/ExaDev/agent-shim/compare/v11.77.0...v11.78.0) (2026-11-01)

### Features

* **doctor:** warn when identities share a login ([3c01c86](https://github.com/ExaDev/agent-shim/commit/3c01c86525f2bcf58ccfe1ae6995912aca15d7aa)), closes [#664](https://github.com/ExaDev/agent-shim/issues/664)
* **identity:** group the identities that share a login ([5d7fe17](https://github.com/ExaDev/agent-shim/commit/5d7fe1766f5dfee093cb488ab3aba1fca7d3d8df))

## [11.77.0](https://github.com/ExaDev/agent-shim/compare/v11.76.0...v11.77.0) (2026-11-01)

### Features

* **launcher:** render a notice row apart from the report's facts ([dfd246d](https://github.com/ExaDev/agent-shim/commit/dfd246dfc67f394b4c42d4350fd91e0300d08bcc))
* **launcher:** say which account a launch bills and flag a move to another ([8d78550](https://github.com/ExaDev/agent-shim/commit/8d78550cd6c7c53c3980ce3b968ee2cc7bc3ea1f))

### Code Refactoring

* **usage:** share the quota window wording with the launch report ([f3a37ec](https://github.com/ExaDev/agent-shim/commit/f3a37ece879672c43f7b15d90e7338f33c28f3d2))

## [11.76.0](https://github.com/ExaDev/agent-shim/compare/v11.75.0...v11.76.0) (2026-11-01)

### Features

* **identity:** name the provider an identity exists for ([386bfa4](https://github.com/ExaDev/agent-shim/commit/386bfa4b4a9d7f14db17ab309267d5f6a1fcd789))
* **identity:** set an identity's provider from the CLI and the config API ([8911911](https://github.com/ExaDev/agent-shim/commit/891191147e2a487c3f9e06144950feb90056d2c3))

## [11.75.0](https://github.com/ExaDev/agent-shim/compare/v11.74.0...v11.75.0) (2026-11-01)

### Features

* **identity:** read, group and describe an identity's account details ([e0c9393](https://github.com/ExaDev/agent-shim/commit/e0c93933665e719d11b75ce981926af89ca4d252))
* **identity:** show account, organisation, role and plan in list and show ([e527070](https://github.com/ExaDev/agent-shim/commit/e527070618656c1f4e9fc7b9a05ec76fb11ed770))

### Documentation

* describe the account details identity list and show print ([9ef8fdb](https://github.com/ExaDev/agent-shim/commit/9ef8fdbfbe116c827b205c5123e4bf0c79b6d1c8))

## [11.74.0](https://github.com/ExaDev/agent-shim/compare/v11.73.0...v11.74.0) (2026-10-31)

### Features

* **statusline:** name the Max 5x plan Max and the Max 20x plan Ultra ([17cdaff](https://github.com/ExaDev/agent-shim/commit/17cdaff1dd56bfde599ee3071351a5df1df87580))

### Bug Fixes

* **deps:** override minimatch below the patched release of GHSA-g3hv-75wg-m249 ([0afc6d9](https://github.com/ExaDev/agent-shim/commit/0afc6d9355b641c579816ecae87b00e6f1a8bb6c))

### Continuous Integration

* aggregate every job into one required check ([121fb2d](https://github.com/ExaDev/agent-shim/commit/121fb2d6ca76a531275adc54f9032df49f016dbd))
* merge labelled pull requests with merge-when-green ([5aa0feb](https://github.com/ExaDev/agent-shim/commit/5aa0feb08c82df3f76cb900c3cf06af673d4ad2d))
* push the release over SSH with a deploy key ([937a73a](https://github.com/ExaDev/agent-shim/commit/937a73a42a5c062129bd7f17ac6c3cb05616b063))
* rebase labelled pull requests that fall behind main ([2382c43](https://github.com/ExaDev/agent-shim/commit/2382c4350eee27825df04375f1beef7f59786918))

### Tests

* **update:** pin the platform the update command tests run under ([9282033](https://github.com/ExaDev/agent-shim/commit/928203384a813690297624ba1bcebc6ee946aba3))

## [11.73.0](https://github.com/ExaDev/agent-shim/compare/v11.72.4...v11.73.0) (2026-10-29)

### Features

* **headroom:** resume an interrupted measurement from its saved records ([364e39b](https://github.com/ExaDev/agent-shim/commit/364e39bb7f646e6e09a780e8a8d2da20bb9c8deb))

## [11.72.4](https://github.com/ExaDev/agent-shim/compare/v11.72.3...v11.72.4) (2026-10-29)

### Build System

* depend on combinatrix 2 ([a724b15](https://github.com/ExaDev/agent-shim/commit/a724b15b65862c294020a9bffea4fcd9a1594d75))

## [11.72.3](https://github.com/ExaDev/agent-shim/compare/v11.72.2...v11.72.3) (2026-10-29)

### Code Refactoring

* **headroom:** generate the measurement matrix with combinatrix ([792815b](https://github.com/ExaDev/agent-shim/commit/792815b0d242ad40026ab3dcbd1ca7eff61decd0))

### Build System

* resolve combinatrix from the registry in the lockfile ([ec588b3](https://github.com/ExaDev/agent-shim/commit/ec588b31b947fbd82e1fdc2fe308b30ea2dbaab0))

## [11.72.2](https://github.com/ExaDev/agent-shim/compare/v11.72.1...v11.72.2) (2026-10-29)

### Bug Fixes

* **frontdoor:** keep Remote Control calls off the headroom hop so the tracker sees them ([cae09c1](https://github.com/ExaDev/agent-shim/commit/cae09c12edf41e488f35efe3869650abdfd81538))

## [11.72.1](https://github.com/ExaDev/agent-shim/compare/v11.72.0...v11.72.1) (2026-10-29)

### Bug Fixes

* **antigravity:** answer a request that does not ask for a stream with one message ([9799c9b](https://github.com/ExaDev/agent-shim/commit/9799c9b96555262f529bcfaf2e6efde2c601ceeb)), references [#642](https://github.com/ExaDev/agent-shim/issues/642)
* **frontdoor:** keep a refused bearer's memory across the attachment that learned it ([3a1e379](https://github.com/ExaDev/agent-shim/commit/3a1e37958fed89b52912f69d213cb714ac1291b8))
* **frontdoor:** settle a request body the client destroyed before it was read ([2e4d4c9](https://github.com/ExaDev/agent-shim/commit/2e4d4c9c3247876321631a1260216cfb15201305))

### Performance Improvements

* **frontdoor:** drop the observation store nothing reads ([5ff2900](https://github.com/ExaDev/agent-shim/commit/5ff2900b3bdaa2060a68e5f8c7ce5d8ec05379a5))
* **selection:** seed the target observations from the newest usage segments ([72360c8](https://github.com/ExaDev/agent-shim/commit/72360c8e9b4a62293c47df2c36b67e55cbbcad2c))

### Tests

* **frontdoor:** enter the hop in the client disconnect tests ([c55f033](https://github.com/ExaDev/agent-shim/commit/c55f0333b90470b8dcb1012c1d8875e209fa2b3e))

## [11.72.0](https://github.com/ExaDev/agent-shim/compare/v11.71.1...v11.72.0) (2026-10-29)

### Features

* **headroom:** generate the measurement matrix from the settings schema ([1ea5b2d](https://github.com/ExaDev/agent-shim/commit/1ea5b2d6b01d9d53c4ae46b8ae54a471f89e2675))

## [11.71.1](https://github.com/ExaDev/agent-shim/compare/v11.71.0...v11.71.1) (2026-10-28)

### Bug Fixes

* **antigravity:** carry the tool_use id on the function call and its response ([3743e57](https://github.com/ExaDev/agent-shim/commit/3743e57adb5c93feb9b921c01bd6b2c510e7bbda)), references [#639](https://github.com/ExaDev/agent-shim/issues/639)

### Tests

* **frontdoor:** pin the request and response a gateway must pass through unchanged ([97e1375](https://github.com/ExaDev/agent-shim/commit/97e13754ac17d7a839af8bc8fdf98108f3f3160e))

## [11.71.0](https://github.com/ExaDev/agent-shim/compare/v11.70.1...v11.71.0) (2026-10-28)

### Features

* **statusline:** write a whole percentage without the decimal ([d858039](https://github.com/ExaDev/agent-shim/commit/d858039a3a43ab5c5c87bc486ecf2bb98bfe916b)), references [#631](https://github.com/ExaDev/agent-shim/issues/631)

## [11.70.1](https://github.com/ExaDev/agent-shim/compare/v11.70.0...v11.70.1) (2026-10-28)

### Bug Fixes

* **statusline:** tell id-less transcript responses apart by the counts as written ([d58d04b](https://github.com/ExaDev/agent-shim/commit/d58d04bcf43888c342e3ea3175e48d4cb79fc2d3)), references [#632](https://github.com/ExaDev/agent-shim/issues/632)

## [11.70.0](https://github.com/ExaDev/agent-shim/compare/v11.69.0...v11.70.0) (2026-10-28)

### Features

* **statusline:** keep the last good context frame and the post-compaction estimate ([1ae78f2](https://github.com/ExaDev/agent-shim/commit/1ae78f28aba8786312858120f8e94809aafdd80f)), references [#571](https://github.com/ExaDev/agent-shim/issues/571)

### Documentation

* **statusline:** describe the context frame drawn after a compaction ([1bf52e9](https://github.com/ExaDev/agent-shim/commit/1bf52e9298d7de3dec29119393ad6d0ddd68151a)), references [#571](https://github.com/ExaDev/agent-shim/issues/571)

## [11.69.0](https://github.com/ExaDev/agent-shim/compare/v11.68.3...v11.69.0) (2026-10-28)

### Features

* **statusline:** read launch.statusline from the config on every render ([f706467](https://github.com/ExaDev/agent-shim/commit/f706467e7bb835d099f16b2abdeddfc4953d43bb))

### Tests

* **statusline:** list liveSettings.ts among the modules that write no words ([abd61ea](https://github.com/ExaDev/agent-shim/commit/abd61eaac46bb14847a3ad60b2d882f87c3fdfe2))

## [11.68.3](https://github.com/ExaDev/agent-shim/compare/v11.68.2...v11.68.3) (2026-10-28)

### Bug Fixes

* **launcher:** find a claude subcommand that follows options ([275c7c6](https://github.com/ExaDev/agent-shim/commit/275c7c6dce48040a60748d156f4b302822bad764)), references [#564](https://github.com/ExaDev/agent-shim/issues/564)

## [11.68.2](https://github.com/ExaDev/agent-shim/compare/v11.68.1...v11.68.2) (2026-10-28)

### Bug Fixes

* **launcher:** give a claude subcommand only the arguments it was typed with ([a18877c](https://github.com/ExaDev/agent-shim/commit/a18877c7dcd694f2168c4a414f4e82044db83933)), references [#564](https://github.com/ExaDev/agent-shim/issues/564)

## [11.68.1](https://github.com/ExaDev/agent-shim/compare/v11.68.0...v11.68.1) (2026-10-28)

### Bug Fixes

* **statusline:** read a range only from a regular file, so a FIFO cannot hold a refresh ([594a875](https://github.com/ExaDev/agent-shim/commit/594a8754b690ca7286b2e675a0983ef52f4cee87)), closes [#628](https://github.com/ExaDev/agent-shim/issues/628)

## [11.68.0](https://github.com/ExaDev/agent-shim/compare/v11.67.5...v11.68.0) (2026-10-27)

### Features

* **frontdoor:** tell Claude Code which limit a provider's spent quota is ([019c887](https://github.com/ExaDev/agent-shim/commit/019c887e4bc9b96c0d2170a7a2b6a271a462745f)), references [#448](https://github.com/ExaDev/agent-shim/issues/448)

## [11.67.5](https://github.com/ExaDev/agent-shim/compare/v11.67.4...v11.67.5) (2026-10-27)

### Bug Fixes

* **statusline:** truncate a response's token counts to whole tokens before summing ([637fe15](https://github.com/ExaDev/agent-shim/commit/637fe15e4246398b480583609ee046ff13f83723)), closes [#614](https://github.com/ExaDev/agent-shim/issues/614)

## [11.67.4](https://github.com/ExaDev/agent-shim/compare/v11.67.3...v11.67.4) (2026-10-27)

### Bug Fixes

* **frontdoor:** let the probes take the bound they wait for ([8699fb4](https://github.com/ExaDev/agent-shim/commit/8699fb40d29ec385ea5becaa4c53d7dc7a8a70a2)), closes [#604](https://github.com/ExaDev/agent-shim/issues/604)
* **statusline:** read a reset time a Date cannot hold as absent ([d6b9f10](https://github.com/ExaDev/agent-shim/commit/d6b9f10bdb0d0706011476c26e53afb8282d3e1b)), closes [#624](https://github.com/ExaDev/agent-shim/issues/624)

## [11.67.3](https://github.com/ExaDev/agent-shim/compare/v11.67.2...v11.67.3) (2026-10-27)

### Bug Fixes

* **frontdoor:** find a supervised session without blocking the door ([8b467e8](https://github.com/ExaDev/agent-shim/commit/8b467e8b49893d2a2f3f6f13e38c1a38b400cb8c))

## [11.67.2](https://github.com/ExaDev/agent-shim/compare/v11.67.1...v11.67.2) (2026-10-27)

### Bug Fixes

* **deps:** override qs past the patched release of GHSA-6pq8-jhm2-2vcw ([9eeccd1](https://github.com/ExaDev/agent-shim/commit/9eeccd1b4f11d16c06e958ae18a6f78d408411c1))
* **frontdoor:** read the headroom keeper's liveness without blocking the door ([e403bb5](https://github.com/ExaDev/agent-shim/commit/e403bb5c8876f45b3548dcc07548a7d1eb48a5b6))
* stop two tests depending on how fast a busy machine runs ([49ad6b1](https://github.com/ExaDev/agent-shim/commit/49ad6b16a0a9338e54fdd7d1677db8354da143d5)), closes [#618](https://github.com/ExaDev/agent-shim/issues/618)

## [11.67.1](https://github.com/ExaDev/agent-shim/compare/v11.67.0...v11.67.1) (2026-10-27)

### Bug Fixes

* **headroom:** cap and rotate the daemon log ([a2f74a6](https://github.com/ExaDev/agent-shim/commit/a2f74a6fb302425732ac5cdebe9d7fe64da86b78)), closes [#615](https://github.com/ExaDev/agent-shim/issues/615)

## [11.67.0](https://github.com/ExaDev/agent-shim/compare/v11.66.3...v11.67.0) (2026-10-27)

### Features

* **statusline:** draw everything claude-hud's default draws by default ([99f790d](https://github.com/ExaDev/agent-shim/commit/99f790d9353f7fc6c02ca4cf3dd63f294315084e))

### Documentation

* **statusline:** describe the default as a superset of claude-hud's ([9c69db7](https://github.com/ExaDev/agent-shim/commit/9c69db79aefbb7aa2312e7b925adb6d8239c8435))

## [11.66.3](https://github.com/ExaDev/agent-shim/compare/v11.66.2...v11.66.3) (2026-10-26)

### Bug Fixes

* **test:** remove the temporary directories a test run creates ([c5f556e](https://github.com/ExaDev/agent-shim/commit/c5f556efc2b04ff12e30089dbaf8aecf10dbfd5f))

## [11.66.2](https://github.com/ExaDev/agent-shim/compare/v11.66.1...v11.66.2) (2026-10-26)

### Bug Fixes

* **frontdoor:** restart a headroom supervisor that died under live launchers ([dffb1ce](https://github.com/ExaDev/agent-shim/commit/dffb1cefcabbd03a53f25ee21a1574ec35cd20fd)), closes [#606](https://github.com/ExaDev/agent-shim/issues/606)

## [11.66.1](https://github.com/ExaDev/agent-shim/compare/v11.66.0...v11.66.1) (2026-10-25)

### Bug Fixes

* **frontdoor:** wait for the keepalive frame instead of a clock ([e22b455](https://github.com/ExaDev/agent-shim/commit/e22b455aca4275eb1c8cbe86a02e5316193aeba9)), closes [#603](https://github.com/ExaDev/agent-shim/issues/603)
* **statusline:** let the real ports take the limit a program may run for ([cee89a2](https://github.com/ExaDev/agent-shim/commit/cee89a2c7c74f4c6143f4c582df5002f42c5299b)), closes [#602](https://github.com/ExaDev/agent-shim/issues/602)

## [11.66.0](https://github.com/ExaDev/agent-shim/compare/v11.65.10...v11.66.0) (2026-10-25)

### Features

* **statusline:** blend the bars' colour with their use or across their width ([c124aba](https://github.com/ExaDev/agent-shim/commit/c124abab864f17c61cbff39baff6d6f9493e9daa))

### Documentation

* **statusline:** describe the bars' gradient modes ([bd6302c](https://github.com/ExaDev/agent-shim/commit/bd6302cb80a5c3d78605a1f29092e3ecd219dd6f))

## [11.65.10](https://github.com/ExaDev/agent-shim/compare/v11.65.9...v11.65.10) (2026-10-25)

### Bug Fixes

* **frontdoor:** keep the watchdog's pending ran-again report across a late check ([ec20c41](https://github.com/ExaDev/agent-shim/commit/ec20c41b2cdf7b3824a0948e675244a8b24887ab)), closes [#587](https://github.com/ExaDev/agent-shim/issues/587)

## [11.65.9](https://github.com/ExaDev/agent-shim/compare/v11.65.8...v11.65.9) (2026-10-25)

### Bug Fixes

* **test:** wait for the respawn marker's text, not its existence ([f81673b](https://github.com/ExaDev/agent-shim/commit/f81673b90c98e1e5404adee796ecbcf6eea3d7f5)), closes [#580](https://github.com/ExaDev/agent-shim/issues/580)

## [11.65.8](https://github.com/ExaDev/agent-shim/compare/v11.65.7...v11.65.8) (2026-10-25)

### Documentation

* record the managed settings, policy limits and pools answers of a Team login ([99791d7](https://github.com/ExaDev/agent-shim/commit/99791d789780e3f518c2fe780f63cf29c8145eda))

## [11.65.7](https://github.com/ExaDev/agent-shim/compare/v11.65.6...v11.65.7) (2026-10-25)

### Documentation

* add the routine write answers and the ultrareview session as observed ([b9f1edd](https://github.com/ExaDev/agent-shim/commit/b9f1eddb3aa4dfff7be4f84f98242f17eb315761))

## [11.65.6](https://github.com/ExaDev/agent-shim/compare/v11.65.5...v11.65.6) (2026-10-25)

### Bug Fixes

* **test:** hold the zombie case's ps run to a limit it cannot reach ([49d9760](https://github.com/ExaDev/agent-shim/commit/49d9760058faa8c0388297a13f9ffd5093769ab6)), closes [#574](https://github.com/ExaDev/agent-shim/issues/574)

## [11.65.5](https://github.com/ExaDev/agent-shim/compare/v11.65.4...v11.65.5) (2026-10-25)

### Documentation

* add the client-only contracts and observed session states ([bcdc7a0](https://github.com/ExaDev/agent-shim/commit/bcdc7a00786a66d764459213594cd8869af2811f))
* add the routine, session list and state values the second capture showed ([117a512](https://github.com/ExaDev/agent-shim/commit/117a5123c841689d7ef3d11896e46716103ce5da))
* record the service contracts behind Claude Code's login-gated features ([1f46460](https://github.com/ExaDev/agent-shim/commit/1f464601fd181d2fc0f64898cbe074ba29d35a85))

## [11.65.4](https://github.com/ExaDev/agent-shim/compare/v11.65.3...v11.65.4) (2026-10-24)

### Bug Fixes

* **frontdoor:** keep a client abort during the routing scan from crashing the door ([3185775](https://github.com/ExaDev/agent-shim/commit/3185775c982e3a5af5d182e8bceaa120f0f009b0))

## [11.65.3](https://github.com/ExaDev/agent-shim/compare/v11.65.2...v11.65.3) (2026-10-24)

### Bug Fixes

* **deps:** move zod, undici and ip-address to their patched releases ([667975c](https://github.com/ExaDev/agent-shim/commit/667975c4725e5fe701896b43e71d75d822914d66))
* **deps:** override fast-uri and body-parser to their patched releases ([cda2f53](https://github.com/ExaDev/agent-shim/commit/cda2f530e94fa4d57bcca886cc176328462555b3))

## [11.65.2](https://github.com/ExaDev/agent-shim/compare/v11.65.1...v11.65.2) (2026-10-22)

### Build System

* **deps:** align the remaining orpc packages with the server bump ([2c59f44](https://github.com/ExaDev/agent-shim/commit/2c59f445df04f0d3e2aca8eb96f6c6f3f065aaa3))

## [11.65.1](https://github.com/ExaDev/agent-shim/compare/v11.65.0...v11.65.1) (2026-10-22)

### Performance Improvements

* **frontdoor:** admit requests from an in-memory view of the session registry ([a9f77f5](https://github.com/ExaDev/agent-shim/commit/a9f77f565777418b7008ceabe61b2fae35d9a771))
* **frontdoor:** answer a launch's models block from the registry view ([1cf5478](https://github.com/ExaDev/agent-shim/commit/1cf5478cf949904d449f7236de98a81d49db3cb1))

### Tests

* **usage:** isolate the in-door launch test from an inherited trust bundle ([0c07d18](https://github.com/ExaDev/agent-shim/commit/0c07d1802dd6b7ea3e79107256fcf753f7397755))

## [11.65.0](https://github.com/ExaDev/agent-shim/compare/v11.64.1...v11.65.0) (2026-10-22)

### Features

* **statusline:** draw a line of your own text and the output of a program ([83a6622](https://github.com/ExaDev/agent-shim/commit/83a66227f16956436bf04b1f39344de2a6ac8022))
* **statusline:** list the extra segment in claude-hud's presets ([638c36b](https://github.com/ExaDev/agent-shim/commit/638c36bcab6944e3d5ef4cc3ef3f1fcf6d3539c6))

### Bug Fixes

* **config:** refuse a dash-led program for the extra command ([2b9fda0](https://github.com/ExaDev/agent-shim/commit/2b9fda00bb9aa3f2077cb013a6e2d4d29e845f46))
* **config:** refuse the statusline's extra command in a project file ([9c957b4](https://github.com/ExaDev/agent-shim/commit/9c957b48b9533eb0dd786a7cf3ccdf0f4bfb1b07))
* **frontdoor:** refuse the extra command in a delegated config write ([7dd9c1f](https://github.com/ExaDev/agent-shim/commit/7dd9c1fd25796698cf72d80d0283b7a35ebb3016))
* **statusline:** ask a word for one more character than is left of the limit ([c2c1c12](https://github.com/ExaDev/agent-shim/commit/c2c1c12c4c3b6a376079579d1772fa2f63530cfc))
* **statusline:** call the display-text cleaner with the name alone ([50a6132](https://github.com/ExaDev/agent-shim/commit/50a61322e2fcbc6e56e94730164bc236e97b2cc9))
* **statusline:** draw the first line of output that only happens to parse as JSON ([392b8eb](https://github.com/ExaDev/agent-shim/commit/392b8ebab7f17eea2f54ffa2aeb1388738c4f0f6))
* **statusline:** keep apart the words an extra command's output separates with a tab ([912c083](https://github.com/ExaDev/agent-shim/commit/912c083c56adc69f2bc5ca43a0a00ddb8aa75498))
* **statusline:** kill a program that outruns its limit with a signal it cannot trap ([edca4d9](https://github.com/ExaDev/agent-shim/commit/edca4d920e24b38ba7c473a3e035974b786724e1))
* **statusline:** refuse output that reaches the size limit under every shell ([917ad7e](https://github.com/ExaDev/agent-shim/commit/917ad7ece26e5e03a506cbef96521d5740564af1))
* **statusline:** run the size-limited command in a form dash accepts, for the extra command only ([97467a1](https://github.com/ExaDev/agent-shim/commit/97467a118f6532b133eeb9db7fcf6677d7ee9c63))
* **statusline:** sweep each stale run directory on its own ([aa355b4](https://github.com/ExaDev/agent-shim/commit/aa355b434a94180789ac98f89be622fc1a783390))
* **statusline:** write a program's output to a file so a leftover process cannot hold the call ([f81693f](https://github.com/ExaDev/agent-shim/commit/f81693f652b82230605c7872f0c04491baacb02e))

### Code Refactoring

* drop execFileSyncBlocking, which nothing calls now ([b1f52b0](https://github.com/ExaDev/agent-shim/commit/b1f52b0eb44c2d5f360e851de40f75cd4f20efae))

### Documentation

* **frontdoor:** name the extra group wherever the API's refusals are listed ([dfc39c4](https://github.com/ExaDev/agent-shim/commit/dfc39c499a9684658018dd33d261e51f1bfeec3f))
* **statusline:** name the runs that merge into one grapheme as read whole ([9ddf159](https://github.com/ExaDev/agent-shim/commit/9ddf159f198658674ea6049f4548778c3c1ce0b5))
* **statusline:** say exactly which layers can set the extra command ([ca91ae0](https://github.com/ExaDev/agent-shim/commit/ca91ae0c7e90b3ab6f8be05fa40ef62ac2adba01))
* **statusline:** say how colourised JSON and an unterminated operating system command are read ([9a749e6](https://github.com/ExaDev/agent-shim/commit/9a749e69e4500d02e59868d9c5fccb23364cdac1))
* **statusline:** say the custom line is a line of its own in the compact layout ([2c5ee2d](https://github.com/ExaDev/agent-shim/commit/2c5ee2dba29e1d38f3c5c2627fb97ca404a8aed8))
* **statusline:** say what the extra command inherits and where it may be set from ([ddd9e41](https://github.com/ExaDev/agent-shim/commit/ddd9e4122eaf4fbcf2d7a11864bc9c47aa7b5da1))
* **statusline:** say where a relative extra command resolves and how control characters are drawn ([a7e7877](https://github.com/ExaDev/agent-shim/commit/a7e787755611c238e3399e6c519627524ebcda1d))
* **statusline:** state what the custom line refuses and how an extra command's output is read ([6a7edf0](https://github.com/ExaDev/agent-shim/commit/6a7edf07fb78da876c59b978d7f48c9ff6322b13))

### Tests

* **config:** prove the extra command is refused in every project file through the real loader ([7f55191](https://github.com/ExaDev/agent-shim/commit/7f55191d23348f4b86c2a43eae839233b609d294))
* **config:** show a project file cannot reach a profile outside the profiles directory by path ([dd7acb8](https://github.com/ExaDev/agent-shim/commit/dd7acb8797c88814c7a4b971b0b9d23f203bd0bc))
* **statusline:** keep git and Jujutsu on a pipe ([e417be5](https://github.com/ExaDev/agent-shim/commit/e417be58ae820d9e3c5adccff6edb32006ceaa6d))
* **statusline:** pin the custom line to a line of its own in the compact layout ([2711ed6](https://github.com/ExaDev/agent-shim/commit/2711ed6bc3d84c9e5bc85cc788ac732a107d32b4))
* **statusline:** pin the owner-only mode of a program's output file ([43b5c71](https://github.com/ExaDev/agent-shim/commit/43b5c71cba28434d4b71c359917c6f22ba870ba3))

### Styles

* **config:** write the full preset's rows key bare, as its siblings are ([5b04776](https://github.com/ExaDev/agent-shim/commit/5b04776dbc57297a83bb6ceaef8a2ca828b697c7))

## [11.64.1](https://github.com/ExaDev/agent-shim/compare/v11.64.0...v11.64.1) (2026-10-22)

### Bug Fixes

* **deps:** move vitest and its coverage provider to the release that patches the mocker advisory ([7e1c0e4](https://github.com/ExaDev/agent-shim/commit/7e1c0e453713c4a43e036dc117c812dc7b9d27b4))

## [11.64.0](https://github.com/ExaDev/agent-shim/compare/v11.63.0...v11.64.0) (2026-10-21)

### Features

* **statusline:** draw what the session is doing as tools, skills, mcp, agents and todos rows ([6dbcd55](https://github.com/ExaDev/agent-shim/commit/6dbcd553bfcd2fa7f4ff2921a41fc28139812d60))
* **statusline:** fold a session's tool calls, agents, todos, skills and servers from its transcript ([6fc9a73](https://github.com/ExaDev/agent-shim/commit/6fc9a730a7c808a307a2c4de8124b77064129b13))
* **statusline:** turn the activity rows on in the presets that claude-hud's turn them on in ([82fa94f](https://github.com/ExaDev/agent-shim/commit/82fa94fc6874f91ec16da8e1a5753aa45bcf64a6))
* **statusline:** write the activity rows' words from the message catalogue ([3b800dd](https://github.com/ExaDev/agent-shim/commit/3b800ddd589970caf2f3c42485e448bb83012ec4))

### Bug Fixes

* **statusline:** do not count history a resumed session writes again, and keep a queued announcement ([b979bcc](https://github.com/ExaDev/agent-shim/commit/b979bcc4f0d9b507295111082e7adb4a8a7c0b37))
* **statusline:** finish a tool call from a result written to the file before it ([74441f6](https://github.com/ExaDev/agent-shim/commit/74441f687a095cfbd3cfd168ddb4a02181673149))
* **statusline:** finish late results, restart a reused task list and keep teammates running ([948000e](https://github.com/ExaDev/agent-shim/commit/948000e0ded1cc04c7671021f6486e5d39aa1637))
* **statusline:** fit the activity rows to the width, count every name, keep English out of the facts ([3a9905f](https://github.com/ExaDev/agent-shim/commit/3a9905f3f4d6ed730c93e3236171b039b50378ba))
* **statusline:** fit the agents and todos rows to the width ([1d1b8dd](https://github.com/ExaDev/agent-shim/commit/1d1b8ddead71344e7c3338bdf3f2fc01a86d7eba))
* **statusline:** keep a mis-stamped call from blinding the activity rows, and seed the end fold ([6538455](https://github.com/ExaDev/agent-shim/commit/65384554eef69c300a523264848ac9b94ba5610e))
* **statusline:** leave out a todo list the end of a long transcript has edited in place ([08c2191](https://github.com/ExaDev/agent-shim/commit/08c21914ed2dc764d2a72e5a290def59f365b174))
* **statusline:** name a task by the identifier its TaskCreate result gives ([d1a790c](https://github.com/ExaDev/agent-shim/commit/d1a790c808d50a84023bdd1aedaf4085931d8269))
* **statusline:** read tool calls only from the records that make and answer them ([d005498](https://github.com/ExaDev/agent-shim/commit/d005498427dbf7dc54b7b305d6dc467829ee0397))
* **statusline:** stop one late call from freezing the replay floor, and keep skipped calls ([0192aa1](https://github.com/ExaDev/agent-shim/commit/0192aa1f273492bdfd2934fa23c4f318038d8e79))
* **statusline:** tell a replayed call from a new one by its time, and keep catch-up lists whole ([24b810c](https://github.com/ExaDev/agent-shim/commit/24b810c20e7016ad116a6b11256bc3cc346b1780))
* **statusline:** tell a running call from an abandoned one by what the transcript shows ([3c21caf](https://github.com/ExaDev/agent-shim/commit/3c21caff48a31ab99181168674fe2bf215057046))

### Code Refactoring

* **statusline:** share the Claude model ID reader, ellipsis cutting and span formatting ([5776979](https://github.com/ExaDev/agent-shim/commit/5776979685236331cb9407f489b9cbc289a6dd96))

### Tests

* **statusline:** pin a finished agent's start of zero, and correct the time fallback's note ([59cc116](https://github.com/ExaDev/agent-shim/commit/59cc11658690dfa65f93515ca238c7717436f2d8))
* **statusline:** pin the boundaries of the transcript reader, the rows' fit and the span formats ([d7c7c0f](https://github.com/ExaDev/agent-shim/commit/d7c7c0fda13c50bc62eaea474a223c8afe9f54f2))
* **statusline:** pin the cap on the text the activity state keeps ([71311c6](https://github.com/ExaDev/agent-shim/commit/71311c6d82aeae154d669c4ac55b053eb88933c1))
* **statusline:** pin the session fold's unrecognised shapes, and mark its equivalents ([9befd09](https://github.com/ExaDev/agent-shim/commit/9befd097084052cadd385616689465b49605c912))

## [11.63.0](https://github.com/ExaDev/agent-shim/compare/v11.62.3...v11.63.0) (2026-10-21)

### Features

* **frontdoor:** answer connections a draining listener accepted before it stopped ([03123fe](https://github.com/ExaDev/agent-shim/commit/03123fe34ddf9fdb0406ad49443a1a32738981b2))
* **frontdoor:** hand the listening sockets to the successor on a planned replacement ([ffb437d](https://github.com/ExaDev/agent-shim/commit/ffb437dd75fb9dc8090daf69cc54ca0659789de6)), references [#561](https://github.com/ExaDev/agent-shim/issues/561)

## [11.62.3](https://github.com/ExaDev/agent-shim/compare/v11.62.2...v11.62.3) (2026-10-21)

### Bug Fixes

* **frontdoor:** keep a door the machine did not schedule instead of replacing it ([1005316](https://github.com/ExaDev/agent-shim/commit/100531683ed0bf8aa40e4dcb7c7fdea98573f9ef)), references [#557](https://github.com/ExaDev/agent-shim/issues/557)
* **frontdoor:** log a stall sample only when the sampler wrote one ([b20fc0f](https://github.com/ExaDev/agent-shim/commit/b20fc0f40129474ef2ccf8046ef2cdb74a7a8255)), references [#557](https://github.com/ExaDev/agent-shim/issues/557)

## [11.62.2](https://github.com/ExaDev/agent-shim/compare/v11.62.1...v11.62.2) (2026-10-20)

### Bug Fixes

* **frontdoor:** prune only the launches the liveness check covered ([281d048](https://github.com/ExaDev/agent-shim/commit/281d04877c2340e8cfb81af7869912c5ab51243f))

## [11.62.1](https://github.com/ExaDev/agent-shim/compare/v11.62.0...v11.62.1) (2026-10-20)

### Bug Fixes

* **deps:** take the patched vite beneath vitest ([047a3fe](https://github.com/ExaDev/agent-shim/commit/047a3fe13a79b5407a523391cb6913beb9d85db1))

## [11.62.0](https://github.com/ExaDev/agent-shim/compare/v11.61.0...v11.62.0) (2026-10-20)

### Features

* **statusline:** choose a named bundle of settings with a preset ([c1ee34d](https://github.com/ExaDev/agent-shim/commit/c1ee34d9ad18b61ca45223cc66e2d57d9fa6d115))
* **statusline:** write the statusline's words from a catalogue and choose their language ([12fc511](https://github.com/ExaDev/agent-shim/commit/12fc511ee5464189cb630ed54c48dbbbb39c2b25))

### Bug Fixes

* **statusline:** define the presets as claude-hud does, and read its Chinese tags ([745df94](https://github.com/ExaDev/agent-shim/commit/745df942ec8fd41dd35afcfa09c43e3b41a7fa1e))
* **statusline:** let each language own the punctuation between labels and values ([fb1672d](https://github.com/ExaDev/agent-shim/commit/fb1672df062311f1d1ac9c7e044c7e0ae13dca97))
* **statusline:** paint the added directories as separate runs, and make writing around a value total ([5901662](https://github.com/ExaDev/agent-shim/commit/5901662a092f15accd0cd30dc6ee0e605038b847))
* **statusline:** say a detached head and a reset time in the catalogue's words ([08df32b](https://github.com/ExaDev/agent-shim/commit/08df32b038e1885f7a37f937d5c7fd60e41de423))

### Documentation

* **statusline:** say that the presets set the token breakdown ([fa22b7d](https://github.com/ExaDev/agent-shim/commit/fa22b7d1883915c41aebb16eb49cf3d41915a883))

### Tests

* **statusline:** classify the rows layout as plumbing, and check presets beside the layout settings ([2d7c543](https://github.com/ExaDev/agent-shim/commit/2d7c543321e4ca6fb520616755664f1350844f2a))
* **statusline:** hold every module that writes for the screen to the catalogue ([6b5ddee](https://github.com/ExaDev/agent-shim/commit/6b5ddeec73de1c4f02cc15612205b5cee09b32d9))
* **statusline:** pin the wording of every message in each language ([34a1b09](https://github.com/ExaDev/agent-shim/commit/34a1b09e26d4a91fdbbd11f924b596048d832dd0))
* **statusline:** refuse a window label that is too long, a language and a preset that do not exist ([4ff4961](https://github.com/ExaDev/agent-shim/commit/4ff49618d7e2dba35bac3b0e0738b32238e03b55))

## [11.61.0](https://github.com/ExaDev/agent-shim/compare/v11.60.2...v11.61.0) (2026-10-20)

### Features

* **statusline:** choose which rows share a line and which are pushed to the right ([348b86f](https://github.com/ExaDev/agent-shim/commit/348b86fbb5caeb0d63b3d3c964921e2ad14accf2))
* **statusline:** draw everything on one line, and a rule below the header ([78f19ad](https://github.com/ExaDev/agent-shim/commit/78f19ad7353e933c58a88ad6f0e3b69ef6129109))
* **statusline:** set the width to draw for when the terminal's is unknown or untrusted ([f90f852](https://github.com/ExaDev/agent-shim/commit/f90f8526a3372410e3ff61b6f050bf0effca7bbd))

### Bug Fixes

* **statusline:** draw to a configured width exactly, and refuse one too narrow to draw in ([27ffbd7](https://github.com/ExaDev/agent-shim/commit/27ffbd7aa82d8bfceb21b4eeaaa22ec04f7c77d3))
* **statusline:** end a run of bars at a row of text that draws nothing ([52c89bb](https://github.com/ExaDev/agent-shim/commit/52c89bb6c08c5155b3795062a12d3fa6282cb90b))
* **statusline:** keep a merge unit's groups to their own alignment on a narrow line ([0fef60c](https://github.com/ExaDev/agent-shim/commit/0fef60ce675e2b1683b7f14d4ac2dc5a8f718829))
* **statusline:** keep the groups of one unit to their own alignment, as the grid always did ([832fdbd](https://github.com/ExaDev/agent-shim/commit/832fdbd95232eb4ef340f9bb175fe88de8249ee7))
* **statusline:** share a line between bar rows only, unless a group says otherwise ([c1ef583](https://github.com/ExaDev/agent-shim/commit/c1ef5839ead5abdf4c6057981862d5ad983c942b))
* **statusline:** treat a merge group with nothing to show like the rows in it ([8a6fc91](https://github.com/ExaDev/agent-shim/commit/8a6fc914e0372b7fabd08d68235deda85fb12f29))

### Documentation

* **statusline:** build the width descriptions from the constants, and say where maxWidth differs ([97dc6e2](https://github.com/ExaDev/agent-shim/commit/97dc6e2a8c734f3dbf500ee605f57af5d977fda0))
* **statusline:** describe how the layout is split from the elements ([2f720f3](https://github.com/ExaDev/agent-shim/commit/2f720f3c88020d3ee474ba55b16420ef52684b7b))
* **statusline:** say how a list of groups is written in the option help and the model ([81dbeb4](https://github.com/ExaDev/agent-shim/commit/81dbeb4f182cd7de9e0fe477b893586361a986d9))
* **statusline:** say what a merge group with nothing to show does ([dde8cb2](https://github.com/ExaDev/agent-shim/commit/dde8cb29d2a6fb699a45885924153ec024db7906))

### Tests

* **statusline:** pin the one bar to a row that units of their own may fall back to ([6dfe59f](https://github.com/ExaDev/agent-shim/commit/6dfe59f50dd7fadb7f6d28fd440a80502fcd73ff))

## [11.60.2](https://github.com/ExaDev/agent-shim/compare/v11.60.1...v11.60.2) (2026-10-20)

### Bug Fixes

* **config:** derive the longest name from the files made beside it, and guard the door's stat ([ac0ff6a](https://github.com/ExaDev/agent-shim/commit/ac0ff6aa760c4116cc0ff0d8a319f46acb0f636d))
* **config:** hold names to two rules so stored files keep working and no name reaches a path ([006374d](https://github.com/ExaDev/agent-shim/commit/006374d6dbfe3af20533cff282e2093cf469a8d7))
* **config:** keep a name from a configuration file inside the directory it names a file in ([052b3e2](https://github.com/ExaDev/agent-shim/commit/052b3e2e1290a475ada15aeb87349cd834202245))

## [11.60.1](https://github.com/ExaDev/agent-shim/compare/v11.60.0...v11.60.1) (2026-10-20)

### Bug Fixes

* **usage:** plan the door's identity launches over probes run without blocking ([9e2da87](https://github.com/ExaDev/agent-shim/commit/9e2da87d25371875825ec201761534464b40aae8))

## [11.60.0](https://github.com/ExaDev/agent-shim/compare/v11.59.0...v11.60.0) (2026-10-20)

### Features

* **frontdoor:** capture a native stack when a stalled door's main thread cannot be paused ([8b75db1](https://github.com/ExaDev/agent-shim/commit/8b75db127ee53407c953b8c46b59f94dff83e4cd))

### Bug Fixes

* **frontdoor:** keep replacing a stalled door with a growing cooldown instead of stopping ([0f580ee](https://github.com/ExaDev/agent-shim/commit/0f580eebd7eb78db9ad0e803f1d9fb67f781f364))

### Documentation

* **architecture:** the front door never blocks its event loop, and how that is enforced ([1f08d20](https://github.com/ExaDev/agent-shim/commit/1f08d2090a60cc4feec2baa6461966e6667afb05))

## [11.59.0](https://github.com/ExaDev/agent-shim/compare/v11.58.0...v11.59.0) (2026-10-20)

### Features

* **statusline:** draw a session's token totals as a row ([116f404](https://github.com/ExaDev/agent-shim/commit/116f4043b889b384d88fb3af55d358bd90c9ee95))
* **statusline:** give the context row claude-hud's options ([cc71a14](https://github.com/ExaDev/agent-shim/commit/cc71a142a51cb4056500f98becd07a5322439ac7))
* **statusline:** let a layer unset an optional setting a shallower layer set ([ef42605](https://github.com/ExaDev/agent-shim/commit/ef426050f57e9adbbcbf99e4e3806d827e8904f6))

### Bug Fixes

* **statusline:** catch up with a long transcript a read at a time ([a6bd9fd](https://github.com/ExaDev/agent-shim/commit/a6bd9fde8ba9f34beddcf1d11ec6e942b6bfbe5a))
* **statusline:** keep the cache tier an early write showed while catching up ([55433d4](https://github.com/ExaDev/agent-shim/commit/55433d4e3672b8b47334d982b7eddeae9cbb99b6))
* **statusline:** keep the end of a long transcript's facts right while catching up ([3743711](https://github.com/ExaDev/agent-shim/commit/3743711cc7c3d406c52a40f1f15caba5cf338948))
* **statusline:** make the context row's edge cases and unset settings exact ([16a43fd](https://github.com/ExaDev/agent-shim/commit/16a43fdab4f49c44b8a634923405b86e3aa21cda))

### Documentation

* **statusline:** describe how the compaction count and keys without defaults behave ([a880459](https://github.com/ExaDev/agent-shim/commit/a880459a23ebc3f841f6716e5948450f05861bbd))
* **statusline:** state when the end of a long transcript sets a fact at once ([a2f6c34](https://github.com/ExaDev/agent-shim/commit/a2f6c3433481a6a98013005c0825fa3eb2ca80dc))

### Tests

* **statusline:** cover the end of a long transcript at its edges ([3af5f56](https://github.com/ExaDev/agent-shim/commit/3af5f5608feddcab4a9e7202123018d2d257fb61))
* **statusline:** pin the context row at exactly its thresholds ([68b2c61](https://github.com/ExaDev/agent-shim/commit/68b2c61057186ccf50e1fcf0e40b1b1ed60caf0a))

## [11.58.0](https://github.com/ExaDev/agent-shim/compare/v11.57.1...v11.58.0) (2026-10-20)

### Features

* **statusline:** draw the session from its transcript, as claude-hud does ([67a4f14](https://github.com/ExaDev/agent-shim/commit/67a4f1481197a2a3d2b0c389ae087492eef73cf1))
* **statusline:** read the session transcript incrementally for the elements ([04a3d4c](https://github.com/ExaDev/agent-shim/commit/04a3d4c39cf2aa59c12a4f39a710a4a526737a20))

### Bug Fixes

* **statusline:** forget old session caches whichever kind of file is written first ([a3581aa](https://github.com/ExaDev/agent-shim/commit/a3581aa7f576de2036356945e86a264564b974f3))
* **statusline:** write the session start under the clock settings ([df550b8](https://github.com/ExaDev/agent-shim/commit/df550b87a47fd799d6caeeea5e6d62df3adbae48))

## [11.57.1](https://github.com/ExaDev/agent-shim/compare/v11.57.0...v11.57.1) (2026-10-20)

### Bug Fixes

* **frontdoor:** resolve a launch without blocking the event loop ([497ab36](https://github.com/ExaDev/agent-shim/commit/497ab3631fad879059a4c2f0e995783b0847ae6b))

### Code Refactoring

* **spawn:** route every synchronous spawn through a wrapper that refuses inside the door ([935d80f](https://github.com/ExaDev/agent-shim/commit/935d80f723a399ec4ea16b26e113afee1bf7b649))

## [11.57.0](https://github.com/ExaDev/agent-shim/compare/v11.56.1...v11.57.0) (2026-10-20)

### Features

* **statusline:** draw the session's cost, today's spend, memory and configuration counts ([2c5a443](https://github.com/ExaDev/agent-shim/commit/2c5a44327adb460671336122b015bc3e9ed4b301))
* **statusline:** give the renderer ports to files, state and memory ([e8006b5](https://github.com/ExaDev/agent-shim/commit/e8006b5391e6e55f78fa506309f51b596fcc684c))
* **usage:** record the client's conversation id on each request ([8fa5fde](https://github.com/ExaDev/agent-shim/commit/8fa5fde19b0a979ec45305eeaa001fddd825be67))

### Bug Fixes

* **statusline:** remove the duplicate boolean key kind and test the width and link handling ([a9755ac](https://github.com/ExaDev/agent-shim/commit/a9755acd844e9b7380568a461c766335374186cf))

## [11.56.1](https://github.com/ExaDev/agent-shim/compare/v11.56.0...v11.56.1) (2026-10-20)

### Bug Fixes

* **frontdoor:** answer the door's own liveness without reading the process table ([2cef79a](https://github.com/ExaDev/agent-shim/commit/2cef79a340de1c8fc1ae194e4ee5c40a4f865ce8))

## [11.56.0](https://github.com/ExaDev/agent-shim/compare/v11.55.0...v11.56.0) (2026-10-20)

### Features

* **credential:** resolve a credential without blocking the calling thread ([36fa5c7](https://github.com/ExaDev/agent-shim/commit/36fa5c79f41aaaaf20a2986090b1272272be1422))

### Bug Fixes

* **frontdoor:** resolve provider credentials without blocking the event loop ([2be1a14](https://github.com/ExaDev/agent-shim/commit/2be1a14ba173ad780816a052ca782e1332d2a89f))

## [11.55.0](https://github.com/ExaDev/agent-shim/compare/v11.54.1...v11.55.0) (2026-10-20)

### Features

* **statusline:** configure how the quota row shows usage and resets ([c7c88ee](https://github.com/ExaDev/agent-shim/commit/c7c88eee0c27325c9fa701bf3bbecf94beb3adfc))

### Bug Fixes

* **statusline:** decide that text draws nothing by its width, in one shared definition ([5959dc8](https://github.com/ExaDev/agent-shim/commit/5959dc827ab3da201941a9424cc20433887c7397))
* **statusline:** drop model names a person cannot see and test the quota row's wrapping by columns ([6a7e28c](https://github.com/ExaDev/agent-shim/commit/6a7e28ca428e76ec4bf924f08be4fe46c9f396a4))
* **statusline:** keep escape sequences whole when cutting text to a width ([98f894f](https://github.com/ExaDev/agent-shim/commit/98f894f40cbfef0aa606f550d889f7292af7cfe1))
* **statusline:** keep legitimate names whole and measure labels and bar glyphs in columns ([69ae32b](https://github.com/ExaDev/agent-shim/commit/69ae32b25ebcca1d9270f9fab73e0dd121363e0c))
* **statusline:** keep word breaks and Hangul clusters when cleaning a name ([41876d4](https://github.com/ExaDev/agent-shim/commit/41876d4dfbe3bc4fc055412acf1438a2672f0673))
* **statusline:** measure a line in terminal columns, not UTF-16 units ([37ba6ab](https://github.com/ExaDev/agent-shim/commit/37ba6ab7e4e731f085a60a7dd5837730564730a8))
* **statusline:** show seconds for a reset less than a minute away ([1fafce5](https://github.com/ExaDev/agent-shim/commit/1fafce5a6236d4bcedd3f9d9214215f4bfffaa04))
* **statusline:** wrap the quota row's text forms and tell wall-clock times as the locale does ([eb91151](https://github.com/ExaDev/agent-shim/commit/eb91151ce711009909f74239512ebafdf38d3dae))
* **statusline:** write wall-clock times in the locale's own short time form ([b50d5ea](https://github.com/ExaDev/agent-shim/commit/b50d5eab0993d5d63e5f999f24feb66d46e4aaca))

### Code Refactoring

* **frontdoor:** take the subscription window lengths from the pool ranking ([e39078e](https://github.com/ExaDev/agent-shim/commit/e39078e5300c19de56111a566279e06081d83aa0))
* **statusline:** drop unused state from the width cut and write glyphs as escapes ([e2ab29b](https://github.com/ExaDev/agent-shim/commit/e2ab29b1a88cfcb9a87f3312761556721a27232f))

### Documentation

* **statusline:** state the duration form by what it writes ([5e24ea1](https://github.com/ExaDev/agent-shim/commit/5e24ea143120bb715556ed272b4e639a459c95c1))

### Tests

* **statusline:** pin the Hangul jamo ranges that keep a filler in its cluster ([5576549](https://github.com/ExaDev/agent-shim/commit/557654912e3f8591106c75bad3d40b7ca7de41e6))

## [11.54.1](https://github.com/ExaDev/agent-shim/compare/v11.54.0...v11.54.1) (2026-10-20)

### Bug Fixes

* **frontdoor:** read session liveness without blocking the door's event loop ([dc1ba10](https://github.com/ExaDev/agent-shim/commit/dc1ba108c5b3d183ab8ff94fd4bd062e6b38ba50))

## [11.54.0](https://github.com/ExaDev/agent-shim/compare/v11.53.0...v11.54.0) (2026-10-20)

### Features

* **statusline:** model and identity segments ([09746c7](https://github.com/ExaDev/agent-shim/commit/09746c73938e7395f96ac67c611c50554a10333c))
* **statusline:** read the end of a file through the ports ([492015e](https://github.com/ExaDev/agent-shim/commit/492015e3bd0192347d1ef754c6f29619596ab516))

### Bug Fixes

* **statusline:** find the newest assistant record by reading the transcript backwards ([6003185](https://github.com/ExaDev/agent-shim/commit/60031857701e34ef18afd93cbb19e2ec68938d74))
* **statusline:** read dated model ids and an empty configuration directory correctly ([08ee49d](https://github.com/ExaDev/agent-shim/commit/08ee49d1dc6bba4e3f7c9c1c025aecd1d1820288))

### Tests

* **statusline:** cut a chunk edge inside a multi-byte character of the model and advisor ([3defed4](https://github.com/ExaDev/agent-shim/commit/3defed4f0c12c6573d3e7dfa2492a650c80e1441))

## [11.53.0](https://github.com/ExaDev/agent-shim/compare/v11.52.1...v11.53.0) (2026-10-19)

### Features

* **statusline:** draw the project path, version control status and changed files ([8e7f5ee](https://github.com/ExaDev/agent-shim/commit/8e7f5ee4f3a7aee1e631eb2c6b4eae6b1a9cfc9b))
* **statusline:** let elements inspect the file system and clean untrusted text ([ae04835](https://github.com/ExaDev/agent-shim/commit/ae04835b5072d9bcb1cda4546b8eaec08fc905b5))

## [11.52.1](https://github.com/ExaDev/agent-shim/compare/v11.52.0...v11.52.1) (2026-10-19)

### Code Refactoring

* **statusline:** give elements the client's payload and ports to the machine ([6380b51](https://github.com/ExaDev/agent-shim/commit/6380b51e10b2e14a136202bfbb2a8faefb2bbcf2))

## [11.52.0](https://github.com/ExaDev/agent-shim/compare/v11.51.0...v11.52.0) (2026-10-19)

### Features

* **statusline:** colour the statusline by role and choose the bar characters ([fe5746c](https://github.com/ExaDev/agent-shim/commit/fe5746c768670756612635fcd75ef8d755063f71)), references [#rrggbb](https://github.com/ExaDev/agent-shim/issues/rrggbb)

## [11.51.0](https://github.com/ExaDev/agent-shim/compare/v11.50.2...v11.51.0) (2026-10-19)

### Features

* **statusline:** track parity with claude-hud setting by setting ([24ee711](https://github.com/ExaDev/agent-shim/commit/24ee7119622f5a75b7fd1b393a26e8ae34126a39))

### Code Refactoring

* **statusline:** group the settings and split the renderer into elements ([9896d1c](https://github.com/ExaDev/agent-shim/commit/9896d1cafaf2ef4dcff24ecb611dfd534dc3d229))

### Documentation

* describe the grouped statusline settings ([e2d8a9b](https://github.com/ExaDev/agent-shim/commit/e2d8a9bf2733f4360cb4b709f09d5d0a7d5ec6aa))

## [11.50.2](https://github.com/ExaDev/agent-shim/compare/v11.50.1...v11.50.2) (2026-10-19)

### Bug Fixes

* **ci:** apply the GitHub Packages scope only after the alias job's install ([a7d2134](https://github.com/ExaDev/agent-shim/commit/a7d21340ef66e4ec5cd6957e20007027acab29c8))

## [11.50.1](https://github.com/ExaDev/agent-shim/compare/v11.50.0...v11.50.1) (2026-10-19)

### Bug Fixes

* **ci:** authenticate the GitHub Packages alias job's install ([653463a](https://github.com/ExaDev/agent-shim/commit/653463a42fef6e7ec94d5f7e608ba2ff2c8fe012))

## [11.50.0](https://github.com/ExaDev/agent-shim/compare/v11.49.2...v11.50.0) (2026-10-19)

### Features

* **statusline:** configure the built-in statusline through the launch cascade ([7c2035a](https://github.com/ExaDev/agent-shim/commit/7c2035aba29ae97e9840a745e53a44a741953bd5))
* **statusline:** set the statusline's appearance on a profile ([ff2428d](https://github.com/ExaDev/agent-shim/commit/ff2428d7801a4cc6176102e81a9a6126ec5b0403))

### Documentation

* describe the statusline settings ([3fbb69a](https://github.com/ExaDev/agent-shim/commit/3fbb69ae1e5bc97a9adfa27e2e6b31e53dd72677))

## [11.49.2](https://github.com/ExaDev/agent-shim/compare/v11.49.1...v11.49.2) (2026-10-19)

### Bug Fixes

* **update:** classify an npm global under Homebrew's prefix as npm ([4d32400](https://github.com/ExaDev/agent-shim/commit/4d32400e4139c230e303195e3d56c78b70cb8364))

## [11.49.1](https://github.com/ExaDev/agent-shim/compare/v11.49.0...v11.49.1) (2026-10-19)

### Bug Fixes

* **codex:** classify quota windows by length and report utilisation as a fraction ([3b2105b](https://github.com/ExaDev/agent-shim/commit/3b2105bfe9048726413eee52c50c74accc5090e9))
* **statusline:** ignore quota windows whose reset has passed ([42dc36e](https://github.com/ExaDev/agent-shim/commit/42dc36e053ae4cbfa8860be1db4849e45c2e4e47))

## [11.49.0](https://github.com/ExaDev/agent-shim/compare/v11.48.0...v11.49.0) (2026-10-19)

### Features

* **frontdoor:** name the cause of a door's exit in its own log ([0ff81f9](https://github.com/ExaDev/agent-shim/commit/0ff81f9791552a2da91c7ee06f6a53c8a56d064d))
* **frontdoor:** retire by draining, so open tunnels survive a replacement ([abe1ae4](https://github.com/ExaDev/agent-shim/commit/abe1ae45749e86bd44fb79937e733c15e604e89e))

### Bug Fixes

* **frontdoor:** count launches of an earlier door generation as the current door's ([62462d8](https://github.com/ExaDev/agent-shim/commit/62462d86aecd12ef1a2f3af0779a40a0770f48c8))
* **frontdoor:** finish the drain's lifecycle: one door's work, one SIGTERM, one mark ([5c5aa7b](https://github.com/ExaDev/agent-shim/commit/5c5aa7b21178266d4bd588d957b572a59e14c357))

## [11.48.0](https://github.com/ExaDev/agent-shim/compare/v11.47.0...v11.48.0) (2026-10-19)

### Features

* **launcher:** keep configured hosts off the front door ([4dcfcc9](https://github.com/ExaDev/agent-shim/commit/4dcfcc957fa65efb7d5d8b858946d1943513ba27))

## [11.47.0](https://github.com/ExaDev/agent-shim/compare/v11.46.0...v11.47.0) (2026-10-19)

### Features

* **providers:** rename a provider without stranding running sessions ([5667f2a](https://github.com/ExaDev/agent-shim/commit/5667f2ae3d62d86047dd900b47898159841858f1))

## [11.46.0](https://github.com/ExaDev/agent-shim/compare/v11.45.0...v11.46.0) (2026-10-18)

### Features

* **frontdoor:** resolve every model name through the models block, and drop route-by-name ([a6769db](https://github.com/ExaDev/agent-shim/commit/a6769db08a4cb95581abff505bc0dd0a4c699a10))

## [11.45.0](https://github.com/ExaDev/agent-shim/compare/v11.44.5...v11.45.0) (2026-10-18)

### Features

* **frontdoor:** route provider-qualified model names on every session ([f70ba38](https://github.com/ExaDev/agent-shim/commit/f70ba38dd9cc5912d792991cc5f316028e4f7547))

## [11.44.5](https://github.com/ExaDev/agent-shim/compare/v11.44.4...v11.44.5) (2026-10-18)

### Bug Fixes

* **frontdoor:** start a watchdog replacement under the launcher's start lock ([23752cd](https://github.com/ExaDev/agent-shim/commit/23752cda7c0de24213621f219386b57590c2dcae))

## [11.44.4](https://github.com/ExaDev/agent-shim/compare/v11.44.3...v11.44.4) (2026-10-18)

### Bug Fixes

* **frontdoor:** retry preferred port on bind and check log existence with stat ([7f27a9b](https://github.com/ExaDev/agent-shim/commit/7f27a9b82fe94ea7fd5c4e07f12aa44d3d1aa5e2))

## [11.44.3](https://github.com/ExaDev/agent-shim/compare/v11.44.2...v11.44.3) (2026-10-18)

### Bug Fixes

* **frontdoor:** recognise a translator's model choice from the request and response bodies ([1849879](https://github.com/ExaDev/agent-shim/commit/1849879e34949c4060bd5978733368b3c9addbc9))

## [11.44.2](https://github.com/ExaDev/agent-shim/compare/v11.44.1...v11.44.2) (2026-10-18)

### Bug Fixes

* **frontdoor:** carry a route's model choice back through the headroom hop ([f530087](https://github.com/ExaDev/agent-shim/commit/f5300875076c957057ee2c00d8ffd911040ccf2f))

## [11.44.1](https://github.com/ExaDev/agent-shim/compare/v11.44.0...v11.44.1) (2026-10-18)

### Bug Fixes

* **frontdoor:** always leave a replacement door behind a watchdog kill ([403f924](https://github.com/ExaDev/agent-shim/commit/403f924b598231609c7978cf4a0a38a656f1744f))

### Continuous Integration

* drop install and cache work the CI tasks never use ([e935b65](https://github.com/ExaDev/agent-shim/commit/e935b6510a24d4177d76e256fe3c8dcfd9ec2044))

## [11.44.0](https://github.com/ExaDev/agent-shim/compare/v11.43.1...v11.44.0) (2026-10-18)

### Features

* **statusline:** name the model a routing choice served beside the session's own ([44eaa47](https://github.com/ExaDev/agent-shim/commit/44eaa47da8315e117df138271cf0eaa0c4425e8f))

## [11.43.1](https://github.com/ExaDev/agent-shim/compare/v11.43.0...v11.43.1) (2026-10-17)

### Bug Fixes

* **frontdoor:** route the names the models block defines from a provider-less session ([9338878](https://github.com/ExaDev/agent-shim/commit/9338878a2370eb8662ca0d85e3bab3314d91cc4d))

## [11.43.0](https://github.com/ExaDev/agent-shim/compare/v11.42.0...v11.43.0) (2026-10-17)

### Features

* **selection:** project a window's own pace and weigh a switch by the conversation it re-sends ([2215a23](https://github.com/ExaDev/agent-shim/commit/2215a239afca1356e227e6154423bffe4f531c11))

## [11.42.0](https://github.com/ExaDev/agent-shim/compare/v11.41.0...v11.42.0) (2026-10-17)

### Features

* **models:** route families and the cascaded models block through launches and the door ([77cde95](https://github.com/ExaDev/agent-shim/commit/77cde957f5c857ffcc5cef9ad89a3efba91cd937))

## [11.41.0](https://github.com/ExaDev/agent-shim/compare/v11.40.5...v11.41.0) (2026-10-17)

### Features

* **models:** group targets into families with identity assertions and family settings ([6a66ac5](https://github.com/ExaDev/agent-shim/commit/6a66ac589601235c6cc10a56a8ccf6966fd72dbf))

## [11.40.5](https://github.com/ExaDev/agent-shim/compare/v11.40.4...v11.40.5) (2026-10-17)

### Bug Fixes

* **frontdoor:** bump the door protocol so a route-by-name launch replaces an older door ([e829ee7](https://github.com/ExaDev/agent-shim/commit/e829ee7faa7ffed78392b463a4acb2b6aa386177))

## [11.40.4](https://github.com/ExaDev/agent-shim/compare/v11.40.3...v11.40.4) (2026-10-17)

### Bug Fixes

* **models:** say how account and family members are served instead of reading as spent ([7cda506](https://github.com/ExaDev/agent-shim/commit/7cda50696a2046c9594e22152541c8eec019bc77))

## [11.40.3](https://github.com/ExaDev/agent-shim/compare/v11.40.2...v11.40.3) (2026-10-17)

### Bug Fixes

* **frontdoor:** keep the replayed request when the Remote Control wrapper observes a resolution ([26b8c97](https://github.com/ExaDev/agent-shim/commit/26b8c977911267d963a6477871fdffb135c261a7))

## [11.40.2](https://github.com/ExaDev/agent-shim/compare/v11.40.1...v11.40.2) (2026-10-17)

### Bug Fixes

* **frontdoor:** write a routed target's wire model name without its context marker ([d05b065](https://github.com/ExaDev/agent-shim/commit/d05b0653bad80d9ac9867743195451d22754a2b4))

## [11.40.1](https://github.com/ExaDev/agent-shim/compare/v11.40.0...v11.40.1) (2026-10-17)

### Bug Fixes

* **launcher:** match only tier-default env keys when a virtual row borrows a tier ([a6304ed](https://github.com/ExaDev/agent-shim/commit/a6304eddf1142a15350261a5f7c1835c9ff1c956))

## [11.40.0](https://github.com/ExaDev/agent-shim/compare/v11.39.0...v11.40.0) (2026-10-17)

### Features

* **frontdoor:** choose a virtual model's member by its mode ([f455778](https://github.com/ExaDev/agent-shim/commit/f4557780a65764d2401697085a5c197df16ab6e5))
* **statusline:** show the target a routing session's last request was served by ([8d2cd42](https://github.com/ExaDev/agent-shim/commit/8d2cd42308675f9add5ebc7590cf9814e442b3d8))

## [11.39.0](https://github.com/ExaDev/agent-shim/compare/v11.38.0...v11.39.0) (2026-10-17)

### Features

* **supervise:** serve an acct model member by relaunching under its identity ([1dfed91](https://github.com/ExaDev/agent-shim/commit/1dfed9166d6976e27092e3f155baf0e399a1f2dc))

## [11.38.0](https://github.com/ExaDev/agent-shim/compare/v11.37.0...v11.38.0) (2026-10-17)

### Features

* **frontdoor:** route qualified model names from a provider-less session ([77d55e3](https://github.com/ExaDev/agent-shim/commit/77d55e31037255c3a46a6ba3ce63750aaaac01f1))

## [11.37.0](https://github.com/ExaDev/agent-shim/compare/v11.36.0...v11.37.0) (2026-10-17)

### Features

* **launcher:** refuse a route-by-name launch when a routed provider's credential is unusable ([7dcc406](https://github.com/ExaDev/agent-shim/commit/7dcc4068e703a179c22801d18b4cefa45df269ec))

## [11.36.0](https://github.com/ExaDev/agent-shim/compare/v11.35.0...v11.36.0) (2026-10-17)

### Features

* **launcher:** list the models catalogue for a session that routes by name ([f73005e](https://github.com/ExaDev/agent-shim/commit/f73005ea93a07039f8f8a1b123f2c44890602304))

## [11.35.0](https://github.com/ExaDev/agent-shim/compare/v11.34.0...v11.35.0) (2026-10-17)

### Features

* **launcher:** route provider-qualified model names by name from any provider session ([0add72d](https://github.com/ExaDev/agent-shim/commit/0add72df58b28d5cd1a0658deb6691e1593cfa00))

## [11.34.0](https://github.com/ExaDev/agent-shim/compare/v11.33.0...v11.34.0) (2026-10-17)

### Features

* **frontdoor:** add a router provider that resolves model names to target providers ([ab1f5b5](https://github.com/ExaDev/agent-shim/commit/ab1f5b50da59199b951636a0beef8fd57eff2a45))

## [11.33.0](https://github.com/ExaDev/agent-shim/compare/v11.32.0...v11.33.0) (2026-10-17)

### Features

* **models:** cascade the models block through profiles, directory rules and committed files ([3b6e36a](https://github.com/ExaDev/agent-shim/commit/3b6e36a8fc290f09a5c9a154b7c93b482a602f90))
* **models:** store virtual models, tiers and prices in the global config ([487c81d](https://github.com/ExaDev/agent-shim/commit/487c81dfbdcbb80e85272d4841efa0f52d94a420))

## [11.32.0](https://github.com/ExaDev/agent-shim/compare/v11.31.1...v11.32.0) (2026-10-17)

### Features

* **models:** add model identity, the selection engine and per-target observations ([cbb2a47](https://github.com/ExaDev/agent-shim/commit/cbb2a4731794d7c2971cff468176ea38aaa356bf))

## [11.31.1](https://github.com/ExaDev/agent-shim/compare/v11.31.0...v11.31.1) (2026-10-17)

### Bug Fixes

* **frontdoor:** serve routed requests and record them under the serving provider ([d80421e](https://github.com/ExaDev/agent-shim/commit/d80421e1775a75a3e29526e4cf605e365c3f1ac7))

## [11.31.0](https://github.com/ExaDev/agent-shim/compare/v11.30.0...v11.31.0) (2026-10-17)

### Features

* **antigravity:** add a virtual auto model that goes wherever there is quota ([4ea472f](https://github.com/ExaDev/agent-shim/commit/4ea472fa6987687499d038de96ce5292838fd5d8))

## [11.30.0](https://github.com/ExaDev/agent-shim/compare/v11.29.0...v11.30.0) (2026-10-17)

### Features

* **launcher:** explain a pool pick by listing every member it ranked ([177845a](https://github.com/ExaDev/agent-shim/commit/177845a2fcf2da62f7dd5132606e7ea49433b424))

## [11.29.0](https://github.com/ExaDev/agent-shim/compare/v11.28.0...v11.29.0) (2026-10-17)

### Features

* **launcher:** print a launch's facts as one aligned report ([0123259](https://github.com/ExaDev/agent-shim/commit/01232596f3671e5d54f6b931138e6cefe3704e32))

## [11.28.0](https://github.com/ExaDev/agent-shim/compare/v11.27.0...v11.28.0) (2026-10-17)

### Features

* **launcher:** hold a launch after its output so it can be read, by a delay or until a key press ([7499178](https://github.com/ExaDev/agent-shim/commit/74991788a9151e003da5718a14a3df750d2db2fd))

## [11.27.0](https://github.com/ExaDev/agent-shim/compare/v11.26.0...v11.27.0) (2026-10-17)

### Features

* **launcher:** collapse unclassified-entry warnings, drop the no-op farm line, colour the log ([bb90231](https://github.com/ExaDev/agent-shim/commit/bb902313ed3a428ca21ebbf9614e0b75e094ba3a))

## [11.26.0](https://github.com/ExaDev/agent-shim/compare/v11.25.0...v11.26.0) (2026-10-17)

### Features

* **provider:** list an http provider's own model catalogue in /model ([f195c8f](https://github.com/ExaDev/agent-shim/commit/f195c8f5140ca673ecfb62c934d20252b324f57e))

## [11.25.0](https://github.com/ExaDev/agent-shim/compare/v11.24.0...v11.25.0) (2026-10-17)

### Features

* **provider:** let a provider declare the models /model lists ([0999170](https://github.com/ExaDev/agent-shim/commit/0999170c35a77f7e06c08449433496bb955f17c4))

## [11.24.0](https://github.com/ExaDev/agent-shim/compare/v11.23.0...v11.24.0) (2026-10-17)

### Features

* **launcher:** list a provider's real models in /model ([255be6a](https://github.com/ExaDev/agent-shim/commit/255be6a4f389164214f9c50c7e7edd074886eff7))

## [11.23.0](https://github.com/ExaDev/agent-shim/compare/v11.22.0...v11.23.0) (2026-10-16)

### Features

* **launcher:** let a provider session run on an identity with no stored login ([c3b5a96](https://github.com/ExaDev/agent-shim/commit/c3b5a965be252e1c9c30c539d463c3a99b319801))

### Bug Fixes

* **doctor:** find an identity's login by the Keychain service name Claude Code uses ([50fa342](https://github.com/ExaDev/agent-shim/commit/50fa3428acf42a3fc8fc3a0b17148af235403315))
* **frontdoor:** wait for the main thread to pause as long as the caller says ([a0c1a14](https://github.com/ExaDev/agent-shim/commit/a0c1a143e37dee504354031dae4ccb56367a23ad)), references [#470](https://github.com/ExaDev/agent-shim/issues/470)

### Documentation

* **launcher:** describe how a provider session authenticates and what Remote Control needs ([27e22f7](https://github.com/ExaDev/agent-shim/commit/27e22f7914d10c354ec2d5778a59ea8e92573ad6))

## [11.22.0](https://github.com/ExaDev/agent-shim/compare/v11.21.1...v11.22.0) (2026-10-16)

### Features

* **frontdoor:** log the machine load and the main thread's frames when the watchdog fires ([b54e396](https://github.com/ExaDev/agent-shim/commit/b54e3961e330a11ff9d9aacec8a2f6d2c5e1fb66)), references [#470](https://github.com/ExaDev/agent-shim/issues/470)

## [11.21.1](https://github.com/ExaDev/agent-shim/compare/v11.21.0...v11.21.1) (2026-10-16)

### Bug Fixes

* **frontdoor:** wait for a stalled door to be gone before the replacement binds ([6019b51](https://github.com/ExaDev/agent-shim/commit/6019b51610dcfc682a4b1a2e38b50819ae89340c)), references [#469](https://github.com/ExaDev/agent-shim/issues/469)

## [11.21.0](https://github.com/ExaDev/agent-shim/compare/v11.20.1...v11.21.0) (2026-10-16)

### Features

* **statusline:** align the bars of every row on one grid ([8b4b834](https://github.com/ExaDev/agent-shim/commit/8b4b8342f6a1abd651359c3421335e3e9ebd3453))

## [11.20.1](https://github.com/ExaDev/agent-shim/compare/v11.20.0...v11.20.1) (2026-10-16)

### Bug Fixes

* **release:** always release a breaking commit as a major ([6f277fb](https://github.com/ExaDev/agent-shim/commit/6f277fb60af2789e7db93a0d2a48484eb4e9c386))

## [11.20.0](https://github.com/ExaDev/agent-shim/compare/v11.19.1...v11.20.0) (2026-10-16)

### Features

* **launcher:** let a supervising launcher fix a launch's session id, conversation and member ([039a2e8](https://github.com/ExaDev/agent-shim/commit/039a2e825b9bbafdeeb63f98300a7e179f2322ac))
* **pool:** add settings for compacting a pool's sessions before their member runs out ([d556eef](https://github.com/ExaDev/agent-shim/commit/d556eef1515c9596e8964807bcfa4c6d7f9f3d35))
* **pool:** resume a session under the next member when its identity runs out of quota ([282ce84](https://github.com/ExaDev/agent-shim/commit/282ce8486e493e7f38fe2ddbcfb9ff13c4c00b3d))
* **supervise:** compact a session's context before its member's quota is spent ([dfad0dc](https://github.com/ExaDev/agent-shim/commit/dfad0dc80e42665c3177a81a12cb76e95026320f))
* **supervise:** record when a supervised session's turns begin and end ([6afe8b3](https://github.com/ExaDev/agent-shim/commit/6afe8b3286bbdeebfa77cccb211e77db8beba486))
* **usage:** leave room for context already moving onto a member when ranking ([b1bf9ee](https://github.com/ExaDev/agent-shim/commit/b1bf9ee82b895186108006a6eb4450095ec41c6b))

## [11.19.1](https://github.com/ExaDev/agent-shim/compare/v11.19.0...v11.19.1) (2026-10-16)

### ⚠ BREAKING CHANGES

* **pool:** the library's `setPool` is replaced by `changePool(paths, name, change)`,
  and `addPool` takes a policy object, `{ preference }`, as its fourth argument instead of
  a preference string.

### Code Refactoring

* **pool:** change a pool through one store function taking a policy object ([8822805](https://github.com/ExaDev/agent-shim/commit/8822805b30aaf3100b5dda51be8517bd37cc8433))

### Continuous Integration

* let a release whose npm publish already landed carry on to its later jobs ([1c11ba1](https://github.com/ExaDev/agent-shim/commit/1c11ba16a14fa6d0932d2fd47c5bf4b1b16cf627))

## [11.19.0](https://github.com/ExaDev/agent-shim/compare/v11.18.0...v11.19.0) (2026-10-16)

### Features

* **config:** warn and ignore a setting this release does not know instead of failing the file ([653a7b6](https://github.com/ExaDev/agent-shim/commit/653a7b685a077ce85d928ab83c13c193204bee11))

## [11.18.0](https://github.com/ExaDev/agent-shim/compare/v11.17.1...v11.18.0) (2026-10-16)

### Features

* **antigravity:** add a setting that degrades a spent tier down the lower tiers ([81d3146](https://github.com/ExaDev/agent-shim/commit/81d3146f75010ea8162299f8083841accb3b82d4))
* **antigravity:** give the fable tier Gemini 4 Argon first and drop GPT-OSS as a fallback ([1edfa49](https://github.com/ExaDev/agent-shim/commit/1edfa49b4cacf26bc73675f9b098d6e1dac719dd))

### Code Refactoring

* **antigravity:** stop exporting a stage builder only its own module uses ([7607e94](https://github.com/ExaDev/agent-shim/commit/7607e94a10017273cfb7b31b41b773f81409614b))

## [11.17.1](https://github.com/ExaDev/agent-shim/compare/v11.17.0...v11.17.1) (2026-10-16)

### Bug Fixes

* **antigravity:** send tool schemas to the backend as whole JSON Schema ([f67bd8b](https://github.com/ExaDev/agent-shim/commit/f67bd8b01d779f4275783a86ba7b99d2b9a653e7))

## [11.17.0](https://github.com/ExaDev/agent-shim/compare/v11.16.0...v11.17.0) (2026-10-16)

### Features

* **antigravity:** keep a session on its routed model and spend running windows first ([cad604b](https://github.com/ExaDev/agent-shim/commit/cad604bc946c580edb026d8958c86c03d40469c6))
* **antigravity:** lead the opus and sonnet tiers with their matching Claude model ([c10ff8c](https://github.com/ExaDev/agent-shim/commit/c10ff8ce6b6078b766ee0f574e577c063753049e))
* **antigravity:** rank fallback candidates by the allowance their windows would lose ([c44d3d6](https://github.com/ExaDev/agent-shim/commit/c44d3d6d1a56b120ad54eda5526084aa04428445))
* **antigravity:** route a tier or alias across candidate models by available quota ([1ca0f70](https://github.com/ExaDev/agent-shim/commit/1ca0f70aafa9c85cf22021a77c56b4528ab7de5d))
* **antigravity:** ship quota routing across model families as the tier default ([ff15c97](https://github.com/ExaDev/agent-shim/commit/ff15c9725545c2da6982317cbf0f5ce900a563e8))

### Code Refactoring

* **antigravity:** stop exporting two names only their own modules use ([c458e5e](https://github.com/ExaDev/agent-shim/commit/c458e5e66090c181eabccf088ce5279f5b7248f8))

## [11.16.0](https://github.com/ExaDev/agent-shim/compare/v11.15.0...v11.16.0) (2026-10-16)

### Features

* **antigravity:** select any backend model with /model, and map names with aliases ([9fc8737](https://github.com/ExaDev/agent-shim/commit/9fc8737f451b575ebe859b20e1ce66d58f7cf5fa))
* **statusline:** draw every Antigravity model family's quota window ([f7dae82](https://github.com/ExaDev/agent-shim/commit/f7dae82da753dc9ef837fbf8cc897abae5287489))

## [11.15.0](https://github.com/ExaDev/agent-shim/compare/v11.14.0...v11.15.0) (2026-10-16)

### Features

* **statusline:** colour the cache hit percentage by its band ([d0e93a8](https://github.com/ExaDev/agent-shim/commit/d0e93a89493d70563dc2b20f7886b041cf3bd785))
* **statusline:** show what headroom saved the session ([bc083c4](https://github.com/ExaDev/agent-shim/commit/bc083c49b31458efe1afe93d772119be7b2c5529)), closes [#447](https://github.com/ExaDev/agent-shim/issues/447)

### Bug Fixes

* **antigravity:** report Gemini 4 Argon from its own weekly window ([71c0a1d](https://github.com/ExaDev/agent-shim/commit/71c0a1d7fa3de777ff762c0fb70cc17533371a1c))
* **antigravity:** sign a tool call the door never saw with the backend's bypass value ([dd2a7dc](https://github.com/ExaDev/agent-shim/commit/dd2a7dc755384475de80d9b46d0aaf7472cd1623))
* **antigravity:** translate a quota rejection into the limit it is ([a033284](https://github.com/ExaDev/agent-shim/commit/a033284de02d69d34eb1a79ec50ee52f8a8cb4d3))
* **statusline:** show the headroom saving percentage with readable precision ([51c0827](https://github.com/ExaDev/agent-shim/commit/51c08278ed92320deb6586d51a2c64933092a718))

### Code Refactoring

* stop exporting a headroom timeout and a quota window type only their own modules use ([b274bc9](https://github.com/ExaDev/agent-shim/commit/b274bc90e56eafa75d6df376ca2f6697d71c878a))

### Documentation

* describe the statusline's headroom segment ([a72f06c](https://github.com/ExaDev/agent-shim/commit/a72f06cf3dd06000884e48d84fee87a94c3848d0))

## [11.14.0](https://github.com/ExaDev/agent-shim/compare/v11.13.0...v11.14.0) (2026-10-16)

### Features

* **statusline:** leave the model out when stacked under the Antigravity CLI's line ([a6d8eda](https://github.com/ExaDev/agent-shim/commit/a6d8edad4642375549c70fb60a8781117fb0760e))
* **statusline:** read a providerless session's quota from the client's payload ([7a5bb2a](https://github.com/ExaDev/agent-shim/commit/7a5bb2a28885304876eb73544620831300f33aff)), closes [#446](https://github.com/ExaDev/agent-shim/issues/446)
* **statusline:** read the login account from the session's own profile file ([4544612](https://github.com/ExaDev/agent-shim/commit/4544612a0baacdc8af8df1a60b0f2b7206e6e7fc))
* **statusline:** render the Antigravity CLI's payload ([3882e57](https://github.com/ExaDev/agent-shim/commit/3882e57a83ab62d5a6a6bdc4f929438272cc0e63))

### Bug Fixes

* **statusline:** show a provider session's own usage, never another provider's ([f1a0693](https://github.com/ExaDev/agent-shim/commit/f1a0693e1375ee1aa3b71dc3232efefda3666e8c))

### Code Refactoring

* **antigravity:** share the five-hour and weekly bucket selection ([b4f2e8d](https://github.com/ExaDev/agent-shim/commit/b4f2e8dfe83072ea800d6d77d8eb3c1d1a93b121))
* **statusline:** stop exporting a quota window view only its own module uses ([02bb735](https://github.com/ExaDev/agent-shim/commit/02bb73581fe43c9ff8bdf90b36ff676680a20079))

### Documentation

* describe the statusline for a session outside agent-shim ([e3c4b43](https://github.com/ExaDev/agent-shim/commit/e3c4b43788203776bbb1b23f013b079a5c1a2c97))
* document the statusline under the Antigravity CLI ([dbe3ea3](https://github.com/ExaDev/agent-shim/commit/dbe3ea332303dbd3830f724cc52f30b698af037e))
* note that the statusline reads the Antigravity CLI's stacking setting ([49d6ac2](https://github.com/ExaDev/agent-shim/commit/49d6ac2f3e8009e4c5515049d9edcecdbd709112))

## [11.13.0](https://github.com/ExaDev/agent-shim/compare/v11.12.0...v11.13.0) (2026-10-16)

### Features

* **statusline:** justify the header's segments across the line ([3d72cbc](https://github.com/ExaDev/agent-shim/commit/3d72cbc432d4a40a97f3820ee51531a1e86f60ef))
* **statusline:** name the login account's plan from its organisation and seat ([a3cabed](https://github.com/ExaDev/agent-shim/commit/a3cabed194021303bba54bf4488cc05fb57d1bdb))
* **statusline:** show the OAuth login account and plan beside the provider's ([f647945](https://github.com/ExaDev/agent-shim/commit/f6479455487778881294e2d3058e38d5dad071b2))
* **statusline:** show the provider account, plan and identity on the first line ([f7b4a49](https://github.com/ExaDev/agent-shim/commit/f7b4a4961ad2eef699094a4d255e0485b85dea4d))
* **usage:** read the antigravity account's subscription tier ([7880ebe](https://github.com/ExaDev/agent-shim/commit/7880ebeca4ad7ddd541e4be1a7d7f7c02f55ec62))

### Bug Fixes

* **statusline:** wrap the first line instead of losing its tail ([63cc76f](https://github.com/ExaDev/agent-shim/commit/63cc76f918ef41cbfa1c355702190b2a20463114))
* **usage:** take the antigravity plan from the paid tier, not the code-assist default ([0560fcd](https://github.com/ExaDev/agent-shim/commit/0560fcd94754a97a755981941467c9b06e13a758))

### Code Refactoring

* **statusline:** drop the identity segment from a providerless line ([e9f5d72](https://github.com/ExaDev/agent-shim/commit/e9f5d721b653b862742f6a642018e0abc2b72c80))
* **statusline:** name a provider session's login by its organisation, not its plan ([46f3db1](https://github.com/ExaDev/agent-shim/commit/46f3db1ce367c4eb4ca706fb075bc52ccd506360))
* **statusline:** pack wrapped segments greedily ([0468975](https://github.com/ExaDev/agent-shim/commit/0468975913cc56a46b11341fa8d90b06a71546e0))

## [11.12.0](https://github.com/ExaDev/agent-shim/compare/v11.11.0...v11.12.0) (2026-10-16)

### Features

* **antigravity:** honour a model name's 1m context marker ([bff2aa1](https://github.com/ExaDev/agent-shim/commit/bff2aa19a9f37db97db3d5020db1ac20e67a2f50))
* **cli:** add a statusline entrypoint that enriches and delegates ([dd4acb3](https://github.com/ExaDev/agent-shim/commit/dd4acb305148a581753995bc6f5e5a435bfbd8f2))
* **statusline:** render the built-in line in the Antigravity statusline's own idiom ([9e4f8ad](https://github.com/ExaDev/agent-shim/commit/9e4f8ad19a5049b97cdb115e35187afd5815b895))
* **statusline:** show the model and the prompt cache's hit percentage ([37078e9](https://github.com/ExaDev/agent-shim/commit/37078e9c4074ac8af5345f891b39aa39c6e0317b))

### Bug Fixes

* **antigravity:** report Gemini's implicit cache reads in the usage block ([12fecb5](https://github.com/ExaDev/agent-shim/commit/12fecb51aa78cea5b3197f8cf03c7bbcea443c56))
* **antigravity:** report utilization as the fraction the real API uses ([6b25c42](https://github.com/ExaDev/agent-shim/commit/6b25c42b945d0e1d113cf885bdb5c3697c3d7b24))
* **antigravity:** stop a quota-cache-cold response erasing the known windows ([a3b2934](https://github.com/ExaDev/agent-shim/commit/a3b29343d2f20de6e43ea82c33f1a97beda4928c))
* **statusline:** fit the built-in line inside Claude Code's status line width ([94c37d5](https://github.com/ExaDev/agent-shim/commit/94c37d5add2c1e3225ab285dcef6288b9e147855))

### Code Refactoring

* **statusline:** give the model the first line to itself ([dca286a](https://github.com/ExaDev/agent-shim/commit/dca286a0ce28cce0e34c53ceeb5aa63f85aa0a72))

### Continuous Integration

* retry an artifact upload once after a transient failure ([cd54ce0](https://github.com/ExaDev/agent-shim/commit/cd54ce0d7f935a113bef0fb9d4956477761d83a3))

## [11.11.0](https://github.com/ExaDev/agent-shim/compare/v11.10.0...v11.11.0) (2026-10-16)

### Features

* **usage:** record an antigravity provider's own account and quota windows ([7728932](https://github.com/ExaDev/agent-shim/commit/7728932bf1ba75ad56e1429d390f8982535c1c48))

### Bug Fixes

* **usage:** attribute a provider session's bare requests to its provider ([6388f89](https://github.com/ExaDev/agent-shim/commit/6388f89e1af8809c38c3a12c98c03e8876a4a077))

## [11.10.0](https://github.com/ExaDev/agent-shim/compare/v11.9.0...v11.10.0) (2026-10-16)

### Features

* **antigravity:** complete a bare family member with the request's effort suffix ([745c04c](https://github.com/ExaDev/agent-shim/commit/745c04c81e2024c2f09514aa176a0788fff4a8a5))
* **antigravity:** map every tier onto a Gemini 3.8 flash model ([c2924a7](https://github.com/ExaDev/agent-shim/commit/c2924a773365f8e146e87b374bc435acb36cf677))
* **antigravity:** poll the backend quota summary onto response headers ([cada64a](https://github.com/ExaDev/agent-shim/commit/cada64aa687dc8038885d9f67f76eea80f5e781e))
* **antigravity:** route cloud mode through the Cloud Code proxy endpoint ([ca3760e](https://github.com/ExaDev/agent-shim/commit/ca3760ecf1a683b228de4974dff9a6dbf704ac7f))

### Bug Fixes

* **antigravity:** echo the backend's thought signatures through tool turns ([7b83b4f](https://github.com/ExaDev/agent-shim/commit/7b83b4fe6153957b2786551a209525590a1424a2))
* **antigravity:** translate tool input schemas onto the Cloud Code subset ([f43b209](https://github.com/ExaDev/agent-shim/commit/f43b2098b72fdb6b7ab6775d7416fbb22515bd2f))
* **credential:** unwrap go-keyring-base64 token envelopes ([a3681d5](https://github.com/ExaDev/agent-shim/commit/a3681d575f6b791573a3b6e7c7496fc5e0f5de5c))
* **frontdoor:** scope a provider session's bare /v1/ target before the route serves ([9076630](https://github.com/ExaDev/agent-shim/commit/90766303f562f5ff34909dc78b1a8a247c984bdd))

### Continuous Integration

* **husky:** automate schema regeneration on commit and add typecheck to pre-commit ([b097001](https://github.com/ExaDev/agent-shim/commit/b097001f584d2080f28fe202c9302750903b0ca3))

### Tests

* **antigravity:** cover the xhigh and max effort budgets and the fallback ([644e390](https://github.com/ExaDev/agent-shim/commit/644e3903604bbb5adcd73413433cf6100e80bd7e))

## [11.9.0](https://github.com/ExaDev/agent-shim/compare/v11.8.2...v11.9.0) (2026-10-15)

### Features

* **antigravity:** implement request translation, stream relay, and upstreams ([2ace4c3](https://github.com/ExaDev/agent-shim/commit/2ace4c3eb1feb8bf7c32a858d0fd5465e3e241ec))
* **antigravity:** translate quota to anthropic unified rate-limit headers ([76b6ce8](https://github.com/ExaDev/agent-shim/commit/76b6ce874b11a5f6b6582e4bea4044b2431bc7e2))
* **config:** add antigravity provider schema and configuration types ([4d540ca](https://github.com/ExaDev/agent-shim/commit/4d540caae0887f1a0e723ab5b5243d731d988d5e))
* **frontdoor:** mount antigravity provider routes ([6b7b27a](https://github.com/ExaDev/agent-shim/commit/6b7b27ae3b6b4e962953647dbe67f49ea3e0bd4a))
* **providers:** add antigravity provider cli commands and store support ([c49f2dc](https://github.com/ExaDev/agent-shim/commit/c49f2dcbf8e3eef977476ce63df9a86ec204140d))

### Bug Fixes

* **antigravity:** emit full token usage and normalize finish reasons ([63d76d9](https://github.com/ExaDev/agent-shim/commit/63d76d93b62145bfd979d1a3df20d6e5fa29396f))

### Code Refactoring

* **antigravity:** remove unused acpSchema and unexport internal types ([33d95d5](https://github.com/ExaDev/agent-shim/commit/33d95d595d575c92df82cf1aa1d451962356adaf))
* **codex:** make usage snapshot sidecar write optional ([6e93ed8](https://github.com/ExaDev/agent-shim/commit/6e93ed800b643f9404d7d1a4c0b31051c6824c33))

### Continuous Integration

* **husky:** add schema check and knip to pre-push hook ([06cb555](https://github.com/ExaDev/agent-shim/commit/06cb5555306147b43c7278179ad01d61ced7b6de))
* **husky:** run typecheck before tests in pre-push hook ([0149dc7](https://github.com/ExaDev/agent-shim/commit/0149dc7dcdc91d02a886b8d5dada30743d1f1659))

## [11.8.2](https://github.com/ExaDev/agent-shim/compare/v11.8.1...v11.8.2) (2026-10-14)

### Bug Fixes

* **frontdoor:** log every exit and replace a door its watchdog ended ([61fd5fd](https://github.com/ExaDev/agent-shim/commit/61fd5fd2eb21424851ae7a3078b1a5a655cf4b97))

## [11.8.1](https://github.com/ExaDev/agent-shim/compare/v11.8.0...v11.8.1) (2026-10-13)

### Bug Fixes

* **frontdoor:** stop opting sessions into headroom's mid-turn queueing ([62f3293](https://github.com/ExaDev/agent-shim/commit/62f3293ccb53b13a2770915c7dbaa29661ca0ec5))

## [11.8.0](https://github.com/ExaDev/agent-shim/compare/v11.7.0...v11.8.0) (2026-10-13)

### Features

* **doctor:** probe both front door listeners instead of trusting the supervisor pid ([eebec5b](https://github.com/ExaDev/agent-shim/commit/eebec5b7401842644a0c384e30ce9439ffef9f89)), references [#428](https://github.com/ExaDev/agent-shim/issues/428)

## [11.7.0](https://github.com/ExaDev/agent-shim/compare/v11.6.2...v11.7.0) (2026-10-13)

### Features

* **frontdoor:** end a door whose event loop has stopped running ([cf8c5d5](https://github.com/ExaDev/agent-shim/commit/cf8c5d5c314a9c9923828b80f8fb090c3475f20d)), references [#427](https://github.com/ExaDev/agent-shim/issues/427)

### Bug Fixes

* **frontdoor:** keep the stall action type private to the watchdog ([182bd99](https://github.com/ExaDev/agent-shim/commit/182bd993f1c5c29013d39ef933a38e53e640ff58))
* **frontdoor:** make the watchdog port optional for in-process hosts ([990779b](https://github.com/ExaDev/agent-shim/commit/990779bfc10d10bead0bed73cf89ee401c93d891)), references [#427](https://github.com/ExaDev/agent-shim/issues/427)

## [11.6.2](https://github.com/ExaDev/agent-shim/compare/v11.6.1...v11.6.2) (2026-10-13)

### Bug Fixes

* **usage:** never open a window for an account whose quota has not been read ([a2519e5](https://github.com/ExaDev/agent-shim/commit/a2519e527e68dd07134fed9b0242615c81c8060d))

## [11.6.1](https://github.com/ExaDev/agent-shim/compare/v11.6.0...v11.6.1) (2026-10-13)

### Bug Fixes

* **frontdoor:** never ask ps or probe the door's own held event loop ([8cee855](https://github.com/ExaDev/agent-shim/commit/8cee855361c042d675bb97042fd636de8d742969))

### Tests

* **usage:** fail a launch planned inside the door at its first wait ([767f9a5](https://github.com/ExaDev/agent-shim/commit/767f9a5e6316b739a88d04d70880cd5a70b81c93)), references [#429](https://github.com/ExaDev/agent-shim/issues/429)

## [11.6.0](https://github.com/ExaDev/agent-shim/compare/v11.5.2...v11.6.0) (2026-10-12)

### Features

* **frontdoor:** refuse synchronous launcher coordination in the door process ([f98d231](https://github.com/ExaDev/agent-shim/commit/f98d2314f30515ab9e8db025339e17b9553bb623)), references [#426](https://github.com/ExaDev/agent-shim/issues/426)

## [11.5.2](https://github.com/ExaDev/agent-shim/compare/v11.5.1...v11.5.2) (2026-10-12)

### Bug Fixes

* **frontdoor:** confirm the process before the in-door shortcut ([0737dae](https://github.com/ExaDev/agent-shim/commit/0737dae7b0db9959753c00a59a26b236321063b0)), references [#424](https://github.com/ExaDev/agent-shim/issues/424)
* **frontdoor:** let an explicit replace retire a door that is not answering ([4fa0960](https://github.com/ExaDev/agent-shim/commit/4fa0960705fc076dd7e974f6d1d5ac0fe0c4715e)), references [#424](https://github.com/ExaDev/agent-shim/issues/424)
* **frontdoor:** never probe the door a launch is planned inside ([006106f](https://github.com/ExaDev/agent-shim/commit/006106f990ac9221dbb09bca0a405dd4827aebe7)), references [#424](https://github.com/ExaDev/agent-shim/issues/424)

## [11.5.1](https://github.com/ExaDev/agent-shim/compare/v11.5.0...v11.5.1) (2026-10-12)

### Bug Fixes

* **frontdoor:** never retire a door that has live sessions on a missed probe ([d51ea33](https://github.com/ExaDev/agent-shim/commit/d51ea3304848f47b7ef6ee96a7ab2a4caf7de8ce)), references [#420](https://github.com/ExaDev/agent-shim/issues/420)

## [11.5.0](https://github.com/ExaDev/agent-shim/compare/v11.4.1...v11.5.0) (2026-10-12)

### Features

* **frontdoor:** match each response with its own thread's previous one ([da9e5e9](https://github.com/ExaDev/agent-shim/commit/da9e5e96c4f2e4858aef0091a3788cf91b181962))
* **frontdoor:** take a session off headroom when it breaks the session's prefix ([57f51be](https://github.com/ExaDev/agent-shim/commit/57f51be75011bedb4891fde5a685d35581f2e997))

### Bug Fixes

* **frontdoor:** bound the messages body the pipeline reads whole ([846b66a](https://github.com/ExaDev/agent-shim/commit/846b66a553516ad15ac88aafb9b890fd88bb46f9))
* **frontdoor:** budget a body's lexical tokens when hashing its thread ([2ce1d36](https://github.com/ExaDev/agent-shim/commit/2ce1d3667863539f6f244cfbb8bc4f9667d0eb91))
* **frontdoor:** cap the work a body's lineage costs ([e0f6c51](https://github.com/ExaDev/agent-shim/commit/e0f6c513a803fdd65bd2f88f4381c5af38ebca81))
* **frontdoor:** carry a request's thread on its response, not in a map ([0acf6ec](https://github.com/ExaDev/agent-shim/commit/0acf6ecd8b96318f0b4effa9e65ab484254e6dd6))
* **frontdoor:** compare a response only with its own session's threads ([76261bd](https://github.com/ExaDev/agent-shim/commit/76261bdc6e5f1b49b9cc22b90d8c4ebba1783701))
* **frontdoor:** give a deeply nested body no lineage ([3291492](https://github.com/ExaDev/agent-shim/commit/32914923d58ac1af0221b5f67fead244f00757b0))
* **frontdoor:** hash a request's thread without parsing its body ([10c7981](https://github.com/ExaDev/agent-shim/commit/10c798108f6ceb5c99a9fb989e5fa8051e251823))
* **frontdoor:** read the thread from the hop's own body, bounded ([1a17fd9](https://github.com/ExaDev/agent-shim/commit/1a17fd9a1ade735a79aa91ab4804a3f95e0a0835))

## [11.4.1](https://github.com/ExaDev/agent-shim/compare/v11.4.0...v11.4.1) (2026-10-12)

### Bug Fixes

* **headroom:** pin the default install source to the reconciled fork ([d64d161](https://github.com/ExaDev/agent-shim/commit/d64d16146f6cf627f32ad38c7f061efde23db540)), references [#382](https://github.com/ExaDev/agent-shim/issues/382) [#403](https://github.com/ExaDev/agent-shim/issues/403)

## [11.4.0](https://github.com/ExaDev/agent-shim/compare/v11.3.0...v11.4.0) (2026-10-12)

### Features

* **frontdoor:** treat a small or compacted context as a cache boundary ([c699d21](https://github.com/ExaDev/agent-shim/commit/c699d21943ae78880b3f8e80e09b74afd49bf1d4))

## [11.3.0](https://github.com/ExaDev/agent-shim/compare/v11.2.0...v11.3.0) (2026-10-12)

### Features

* **headroom:** enable or disable routing live, globally or per session ([f091127](https://github.com/ExaDev/agent-shim/commit/f0911275885c34b57e37e87066d6a8699ebf6000))
* **pool:** weigh a resumed conversation's context size when picking ([d0e8bab](https://github.com/ExaDev/agent-shim/commit/d0e8babfdd7307c99cdcb4c9aaeb48f2b6e3cc4b))

## [11.2.0](https://github.com/ExaDev/agent-shim/compare/v11.1.0...v11.2.0) (2026-10-12)

### Features

* **frontdoor:** send a session direct while headroom is unavailable ([b6c408d](https://github.com/ExaDev/agent-shim/commit/b6c408df2f273b88891aa0bf775138364c464633))

## [11.1.0](https://github.com/ExaDev/agent-shim/compare/v11.0.0...v11.1.0) (2026-10-12)

### Features

* **frontdoor:** decide headroom once per session and keep it while its cache is warm ([7f1c715](https://github.com/ExaDev/agent-shim/commit/7f1c7157d23fb434f4b6a230cc4c6c40dd78d3c7))

### Code Refactoring

* **frontdoor:** keep the observed response shape private to the decision ([9fade20](https://github.com/ExaDev/agent-shim/commit/9fade20a9bea36e3125f874d8169845914dfff9d))

## [11.0.0](https://github.com/ExaDev/agent-shim/compare/v10.1.0...v11.0.0) (2026-10-12)

### ⚠ BREAKING CHANGES

* **launcher:** a launch with no provider, headroom or usage setting now depends on the front
  door being up. Opt out with --no-track-usage, AGENT_SHIM_TRACK_USAGE=0, launch.trackUsage:
  false in a profile, rule or the global config, or run with --native.

### Features

* **launcher:** engage the front door for every launch by default ([5bd9cc1](https://github.com/ExaDev/agent-shim/commit/5bd9cc1e3bb488b6e3165ad5a993f3547c4c112a))

## [10.1.0](https://github.com/ExaDev/agent-shim/compare/v10.0.2...v10.1.0) (2026-10-12)

### Features

* **usage:** record whether each request crossed headroom ([b8a788f](https://github.com/ExaDev/agent-shim/commit/b8a788fbecc160008f65c4aaec13603aab366c58))

## [10.0.2](https://github.com/ExaDev/agent-shim/compare/v10.0.1...v10.0.2) (2026-10-12)

### Bug Fixes

* keep a launch waiting while the headroom supervisor installs ([faed4c6](https://github.com/ExaDev/agent-shim/commit/faed4c6540e91e20381a3d330ee0573f71a663e6)), references [#403](https://github.com/ExaDev/agent-shim/issues/403)

## [10.0.1](https://github.com/ExaDev/agent-shim/compare/v10.0.0...v10.0.1) (2026-10-12)

### Bug Fixes

* **frontdoor:** say which attempt failed and whether the client was waiting ([d5a7b8e](https://github.com/ExaDev/agent-shim/commit/d5a7b8ea16f24c6d24239dd81971fc634d906df1))

## [10.0.0](https://github.com/ExaDev/agent-shim/compare/v9.19.1...v10.0.0) (2026-10-12)

### ⚠ BREAKING CHANGES

* **headroom:** ensureHeadroom takes requiredUpstreams in place of
  requiredAllowlistHash, and launchRequiredUpstreams is exported to compute it.
  EnsureHeadroomPorts gains daemonCommandLine. SupervisorPorts.spawnHeadroom
  takes the allowlist file path in place of the allowlist; SupervisorPorts
  gains daemonCommandLine, frontDoorLiveness, daemonLogSize and
  readDaemonLogTail; SupervisorPorts.socketTrust gains readlink, and its lstat
  must report a regular file as the new SocketPathStat kind "file".
  RunDoctorParams.headroom.allowlist is now { drift, file, logPath,
  undeterminedFrontDoors, fileProblem }, where fileProblem is
  { message, repairable }, and RunDoctorParams.frontDoor gains liveSessions.
  headroom status --json replaces allowlistDrifted, allowlistDriftInputs and
  frontDoorOrigin with allowlistFile, allowlistDrift, allowlistFileProblem
  ({ message, repairable }) and undeterminedFrontDoors. The daemon must be a
  headroom build that accepts --allowed-base-urls-file; the default
  headroom.source moves to commit ca7589c5 on the ExaDev headroom fork's main,
  which carries it. An agent-shim root
  whose ancestors fail headroom's rule, such as one under /tmp, can no longer
  route through headroom.

### Features

* **headroom:** serve the allowlist from a file headroom re-reads ([c351b6c](https://github.com/ExaDev/agent-shim/commit/c351b6c94cee5d60bafdf3f196fac090c8eb0088))

### Documentation

* describe the headroom allowlist file and the waiting launch gate ([1d4ad0c](https://github.com/ExaDev/agent-shim/commit/1d4ad0cceb65755822903f14a4c12c1a255434f2))

## [9.19.1](https://github.com/ExaDev/agent-shim/compare/v9.19.0...v9.19.1) (2026-10-12)

### Documentation

* record the Claude Code version the Remote Control task event shapes were read from ([2136326](https://github.com/ExaDev/agent-shim/commit/21363267123844e60a06afbd18b43902d81ba6b3))

## [9.19.0](https://github.com/ExaDev/agent-shim/compare/v9.18.0...v9.19.0) (2026-10-12)

### Features

* merge live Remote Control task events into the agent tree ([47bdfed](https://github.com/ExaDev/agent-shim/commit/47bdfed929724e716945f5d8f4358a2e12edf5ee))

### Bug Fixes

* run window openings and jobs in a child process, not inside the front door ([574a79d](https://github.com/ExaDev/agent-shim/commit/574a79d455f48766d05a69ab386037f0a864da98))

## [9.18.0](https://github.com/ExaDev/agent-shim/compare/v9.17.0...v9.18.0) (2026-10-11)

### Features

* gate the MCP server's reads of session history behind their own grant ([179de1d](https://github.com/ExaDev/agent-shim/commit/179de1d981e2ce2c33f333ccfdeb7362f29c3a72))
* hold a --wait launch for a member that returns before the pick would run dry ([a8c8a73](https://github.com/ExaDev/agent-shim/commit/a8c8a738c25ee2990a6ab0fb0fd2184bb4e6abd2))
* serve the agent tree on the door's typed API ([037b0ac](https://github.com/ExaDev/agent-shim/commit/037b0ac5e02545680e5ccb44045c53e5e0d40cfb))

### Bug Fixes

* drop the unused session summary view type ([9d90d2f](https://github.com/ExaDev/agent-shim/commit/9d90d2f02f92e8462d675ea6f04faded35d9cbe2))

## [9.17.0](https://github.com/ExaDev/agent-shim/compare/v9.16.0...v9.17.0) (2026-10-11)

### Features

* add session list and show commands ([9281914](https://github.com/ExaDev/agent-shim/commit/928191425d574d64e5daa74b313eac9ca91be532))

## [9.16.0](https://github.com/ExaDev/agent-shim/compare/v9.15.1...v9.16.0) (2026-10-11)

### Features

* read a session's agent tree from the transcripts on disk ([104136e](https://github.com/ExaDev/agent-shim/commit/104136e3df5defa2db55ce39aa311f223cbff95b))

### Bug Fixes

* keep depth-less parents eligible and read caller-named task lists in the agent tree ([f44cc16](https://github.com/ExaDev/agent-shim/commit/f44cc169c592d3b1c0290eb7255e22d8fc37eb34))
* keep task metadata and describe the recorded model accurately in the agent tree ([4dd39cf](https://github.com/ExaDev/agent-shim/commit/4dd39cfdbb262cbaaefaaf373e6534bbae688e9c))
* keep the problem schema private to the agent tree schema ([fe7658c](https://github.com/ExaDev/agent-shim/commit/fe7658ccbbdeb8f882c0cee0a1a06fe08426350f))
* read the session-prefixed task list and keep task owners in the agent tree ([8f88271](https://github.com/ExaDev/agent-shim/commit/8f8827134dfb20d8191f28a56beb2ccf6290f26a))
* tolerate unreadable files and read team task stores in the agent tree ([acacae7](https://github.com/ExaDev/agent-shim/commit/acacae7d76f1f1315463083b3bfeeab333345e81))

## [9.15.1](https://github.com/ExaDev/agent-shim/compare/v9.15.0...v9.15.1) (2026-10-11)

### Bug Fixes

* report an errored SDK turn as a failure and keep the door up on an unreadable config ([d448e2a](https://github.com/ExaDev/agent-shim/commit/d448e2ad4b7a6df3489749e8c67b3fcb6feb08dd))
* treat a window's reset reported a fraction of a second apart as one instance ([a70c4fd](https://github.com/ExaDev/agent-shim/commit/a70c4fdeeb45e0a99cdaa74709daf990a464f9ee))

## [9.15.0](https://github.com/ExaDev/agent-shim/compare/v9.14.0...v9.15.0) (2026-10-11)

### Features

* run prompts unattended on a schedule or shortly before a quota window resets ([59af33b](https://github.com/ExaDev/agent-shim/commit/59af33bfa203f85de761258a31339152f7cceb41))

### Bug Fixes

* load only the user's settings in an unattended job run ([1a123d2](https://github.com/ExaDev/agent-shim/commit/1a123d28c9d67bcf0852456d8cf7931bec9d3b63))
* start no MCP server in an unattended job run ([10339c9](https://github.com/ExaDev/agent-shim/commit/10339c9f8ea972ea57fead0cd5369c80d3ac8e3e))

### Documentation

* list the reset-timing modules in the architecture layout ([35e43eb](https://github.com/ExaDev/agent-shim/commit/35e43ebc045a41669a56e4cd166a1a3f1baae484))

## [9.14.0](https://github.com/ExaDev/agent-shim/compare/v9.13.0...v9.14.0) (2026-10-11)

### Features

* open an identity's five-hour window at its anchors ([b87aee0](https://github.com/ExaDev/agent-shim/commit/b87aee007675c60aef9a803be62067ca18459baa))

### Bug Fixes

* keep unattended identity runs off configured providers ([33bf4ea](https://github.com/ExaDev/agent-shim/commit/33bf4ea3a0a114ee33f805a60b1c02fb6244e4e8))

## [9.13.0](https://github.com/ExaDev/agent-shim/compare/v9.12.1...v9.13.0) (2026-10-11)

### Features

* drain and exit a front door superseded by another live supervisor ([dc2d341](https://github.com/ExaDev/agent-shim/commit/dc2d34152838e81c927a8ae6824dadae57ea7100)), references [#371](https://github.com/ExaDev/agent-shim/issues/371)
* hold a --wait launch for an exhausted plan to return instead of spending extra usage ([4a43360](https://github.com/ExaDev/agent-shim/commit/4a4336056860c9b3e91bb3d2189fe313e9d81668))
* record which door a launch was sent to and drain on that door's sessions only ([ef9da01](https://github.com/ExaDev/agent-shim/commit/ef9da01b72c98def998fa23370e1f01020620c82))
* report duplicate front doors and an allowlist that excludes the serving door ([daab002](https://github.com/ExaDev/agent-shim/commit/daab002a357b26aaded658388ed343f193813bbd))

### Code Refactoring

* read the front-door supervisor identity through the shared process parser ([25be7d4](https://github.com/ExaDev/agent-shim/commit/25be7d42d27cfdee9c67b1d79f6324255e93d5e2))

## [9.12.1](https://github.com/ExaDev/agent-shim/compare/v9.12.0...v9.12.1) (2026-10-11)

### Bug Fixes

* retire an unresponsive front door instead of spawning a second beside it ([1817a11](https://github.com/ExaDev/agent-shim/commit/1817a11774109f536cd9093f258acf0e5e21e60b))

### Documentation

* describe how an unresponsive front door is retired before its replacement starts ([8990e8e](https://github.com/ExaDev/agent-shim/commit/8990e8e62ecd9b6dc94ad812ab5aa925193b6bd4))
* describe how Claude Code lays out agents and tasks on disk ([2b82286](https://github.com/ExaDev/agent-shim/commit/2b822864539d06423546b366f387a9c2beccb2fb))

## [9.12.0](https://github.com/ExaDev/agent-shim/compare/v9.11.0...v9.12.0) (2026-10-11)

### Features

* add a subagent and background-task walk to the rig's mock provider ([5f111e3](https://github.com/ExaDev/agent-shim/commit/5f111e309d49819911b3d7038efd027e5d3d13fe))
* list every quota window's reset in one view ([695a809](https://github.com/ExaDev/agent-shim/commit/695a809a6566217a8bea24b84afeae460ed4dec7))

### Bug Fixes

* run the mock provider's subagent walk once per prompt ([e80381e](https://github.com/ExaDev/agent-shim/commit/e80381e9cd235a68cf474ce45dba938d3082a79b))

### Documentation

* describe the agent and task events on the Remote Control read stream ([84f2c1f](https://github.com/ExaDev/agent-shim/commit/84f2c1fcd8aa3646b969a35125dbbbae87cfb3a8))

### Tests

* wait for the permission watcher to register instead of racing it ([b1e9bf2](https://github.com/ExaDev/agent-shim/commit/b1e9bf227ce0e1043fdb97f0a9a6cedc8375c142))

## [9.11.0](https://github.com/ExaDev/agent-shim/compare/v9.10.1...v9.11.0) (2026-10-11)

### Features

* rank pool members on the five-hour reset as well as the weekly one ([ef8148c](https://github.com/ExaDev/agent-shim/commit/ef8148cb890f5ccad9776d6eb91cd3b4531a0efe))

### Documentation

* describe the five-hour term in the pick report's score window ([144e27a](https://github.com/ExaDev/agent-shim/commit/144e27afede81fc95b8413ae5f747df0acbda17c))

## [9.10.1](https://github.com/ExaDev/agent-shim/compare/v9.10.0...v9.10.1) (2026-10-10)

### Bug Fixes

* end the MCP server when its client's input ends ([ecba06f](https://github.com/ExaDev/agent-shim/commit/ecba06fa73f4f6bb8033f1d63a390849fe5c5e9a))

## [9.10.0](https://github.com/ExaDev/agent-shim/compare/v9.9.0...v9.10.0) (2026-10-10)

### Features

* change the MCP server's permissions while it runs ([19d1580](https://github.com/ExaDev/agent-shim/commit/19d1580fd538bbf76436b58c7a45e1520485ce82))

### Documentation

* describe changing the MCP server's permissions at runtime ([8a664c7](https://github.com/ExaDev/agent-shim/commit/8a664c7265d48605ce26003e12a1b4a1519fb7e8))

## [9.9.0](https://github.com/ExaDev/agent-shim/compare/v9.8.0...v9.9.0) (2026-10-10)

### Features

* read a Codex home's account and rate limits through codex app-server ([65b6123](https://github.com/ExaDev/agent-shim/commit/65b612314de7ebb8870248af8e761b982efb17cf))

### Documentation

* describe the Codex account and rate-limit reader ([cece8a5](https://github.com/ExaDev/agent-shim/commit/cece8a5b8af9fe823a32a6e03b1ff0ea2db78f80))

## [9.8.0](https://github.com/ExaDev/agent-shim/compare/v9.7.2...v9.8.0) (2026-10-10)

### Features

* report whether an identity is signed in from account show and doctor ([a607b36](https://github.com/ExaDev/agent-shim/commit/a607b36dbbc15389bc1b95f8e463e764948aca7e))

### Documentation

* describe the sign-in state in account show and doctor ([2514883](https://github.com/ExaDev/agent-shim/commit/2514883c8563db7a0144634146381bf3fcdaa6f2))

## [9.7.2](https://github.com/ExaDev/agent-shim/compare/v9.7.1...v9.7.2) (2026-10-10)

### Bug Fixes

* report cascade diagnostics for a launch with no farm to resync ([954ddbc](https://github.com/ExaDev/agent-shim/commit/954ddbc1f01fb5a79678308f355ccacf228569f1))

## [9.7.1](https://github.com/ExaDev/agent-shim/compare/v9.7.0...v9.7.1) (2026-10-10)

### Bug Fixes

* expose launch.resolve to the read-only MCP tool set ([7cc484e](https://github.com/ExaDev/agent-shim/commit/7cc484eb0e0f278d8579f12642ee2b61483cde8b))

## [9.7.0](https://github.com/ExaDev/agent-shim/compare/v9.6.0...v9.7.0) (2026-10-10)

### Features

* add configuration-management procedures to the typed door API ([25f7046](https://github.com/ExaDev/agent-shim/commit/25f7046fa317adcb6ebab202f7ff06daa0bbf1b3))
* mount the configuration procedures on the door's whole typed API ([21497d4](https://github.com/ExaDev/agent-shim/commit/21497d4d47e2f8f1cb4c0c874144ba04d506bb40))
* require the credential block when a provider's base URL moves over the API ([bd80797](https://github.com/ExaDev/agent-shim/commit/bd8079770960b6cf5f2c15abb7a0b9e1d07765fc))

### Code Refactoring

* share the profile, rule-target, pool-member and credential-cache rules with the stores ([09febbb](https://github.com/ExaDev/agent-shim/commit/09febbb66443a3bea027f31be1f3af1d8315635f))

### Documentation

* describe the configuration procedures and export them from the library ([765422d](https://github.com/ExaDev/agent-shim/commit/765422de67b98f1151ffcb728f046c7dfc159699))

### Tests

* supply the configuration deps to the MCP end-to-end door ([db668f6](https://github.com/ExaDev/agent-shim/commit/db668f6edc5c5473a20b8119fa5c2973c403f8a9))

## [9.6.0](https://github.com/ExaDev/agent-shim/compare/v9.5.1...v9.6.0) (2026-10-10)

### Features

* resolve a launch over the door's typed API without performing it ([13eac1a](https://github.com/ExaDev/agent-shim/commit/13eac1ac22601863e659f48b9d5e0e6cacb0b3d6))
* serve the door's restart, update check and Codex sign-in on the typed API ([84f8450](https://github.com/ExaDev/agent-shim/commit/84f84505db47991bd760babeb3cebb613bd85a4a))
* serve the door's typed API to agents as MCP tools ([ddc2ca8](https://github.com/ExaDev/agent-shim/commit/ddc2ca818a0746a412bf049b2c35cb55bb511555))

### Bug Fixes

* report cascade diagnostics and tolerate an unresolved ambient credential ([afbc023](https://github.com/ExaDev/agent-shim/commit/afbc023d97e15bca1016d7604660c00d31902b30))

### Code Refactoring

* expose the update check, Codex logout and detached self spawn as functions ([e06cff6](https://github.com/ExaDev/agent-shim/commit/e06cff63c0204962d775671be7f222c7160dd451))
* split a launch's decisions from its effects ([9c2acb9](https://github.com/ExaDev/agent-shim/commit/9c2acb96a1791671cc54d1031cd6cbb4c8bfec56))

### Tests

* expect the mcp command among the top-level commands ([55ca824](https://github.com/ExaDev/agent-shim/commit/55ca824709ce63a1f96c4ad8da9e886eafaa9081))
* pin that a resolved launch changes and runs nothing ([3d52d6f](https://github.com/ExaDev/agent-shim/commit/3d52d6f16a7912f52bb7376c4c1940fd9839ae1b))
* supply the lifecycle, Codex and launch deps to the MCP end-to-end door ([9524ba0](https://github.com/ExaDev/agent-shim/commit/9524ba031a877fe58bb66733ea453eea58d12b78))

## [9.5.1](https://github.com/ExaDev/agent-shim/compare/v9.5.0...v9.5.1) (2026-10-10)

### Bug Fixes

* serve the OpenAPI document with each operation's Zod schemas on oRPC v2 ([c4600ce](https://github.com/ExaDev/agent-shim/commit/c4600ce59b60764f7d17a45a6cb3ae9f02d6a6dd))

## [9.5.0](https://github.com/ExaDev/agent-shim/compare/v9.4.3...v9.5.0) (2026-10-10)

### Features

* replace the serving front door in place, and do it on every automatic update ([28e391f](https://github.com/ExaDev/agent-shim/commit/28e391f3c3abc6f6354948e2595ea1e40f1f1c94))

### Tests

* expect the automatic update to spawn with the door restart ([8b97481](https://github.com/ExaDev/agent-shim/commit/8b97481e71b64b5474f3f527648cc8930c9a6623))

## [9.4.3](https://github.com/ExaDev/agent-shim/compare/v9.4.2...v9.4.3) (2026-10-10)

### Bug Fixes

* wait for a fresh bearer once the read stream refuses the observed one ([c391532](https://github.com/ExaDev/agent-shim/commit/c391532f4abb76d29480265b640ae04d28122897))

### Tests

* derive the refreshed bearer from the create bearer ([3ad2bcf](https://github.com/ExaDev/agent-shim/commit/3ad2bcf54b685a434f9e32833f768d7d1f2d0b39))

## [9.4.2](https://github.com/ExaDev/agent-shim/compare/v9.4.1...v9.4.2) (2026-10-10)

### Bug Fixes

* keep the door's source-port range constants module-private ([1614121](https://github.com/ExaDev/agent-shim/commit/1614121dfd05702f3535f8abeb2a03456f7a5c35))
* pool the door's upstream connections and widen its reserved source-port range ([f155194](https://github.com/ExaDev/agent-shim/commit/f1551943e482bd216f2ca0d19a78e671b40327da))

## [9.4.1](https://github.com/ExaDev/agent-shim/compare/v9.4.0...v9.4.1) (2026-10-10)

### Bug Fixes

* replay a headroom hop the daemon resets before any response byte ([39f5877](https://github.com/ExaDev/agent-shim/commit/39f58772884baea1007f1a365590eaa974de956f))

### Continuous Integration

* stop stamping a static platform block on every release ([a9a4b82](https://github.com/ExaDev/agent-shim/commit/a9a4b825ececefd02f21ec9fd79338b417ebfd9c))

## [9.4.0](https://github.com/ExaDev/agent-shim/compare/v9.3.2...v9.4.0) (2026-10-10)

### Features

* show which window a pool member's score is divided by in pool pick ([96a94b4](https://github.com/ExaDev/agent-shim/commit/96a94b4ddc13dbaa162a43238959b2a8b232e3d7))

## [9.3.2](https://github.com/ExaDev/agent-shim/compare/v9.3.1...v9.3.2) (2026-10-10)

### Documentation

* say which window a pool member's score is divided by ([67eb10f](https://github.com/ExaDev/agent-shim/commit/67eb10fb51932c4b6d138afccf3a61a3800b5c5b))

## [9.3.1](https://github.com/ExaDev/agent-shim/compare/v9.3.0...v9.3.1) (2026-10-09)

### Documentation

* say what a running front door re-reads and what needs a restart ([774c685](https://github.com/ExaDev/agent-shim/commit/774c685a95cff6d3eca26489cde8759fe855803b))

## [9.3.0](https://github.com/ExaDev/agent-shim/compare/v9.2.1...v9.3.0) (2026-10-09)

### Features

* record the usage endpoint's extra-usage spend and the remaining rate-limit headers ([d91c22c](https://github.com/ExaDev/agent-shim/commit/d91c22ca85bd6f3ba76fd051cfd1764f67e31bdf))

## [9.2.1](https://github.com/ExaDev/agent-shim/compare/v9.2.0...v9.2.1) (2026-10-09)

### Bug Fixes

* class a seat whose own rate-limit tier is zero as pay-per-use ([da67a89](https://github.com/ExaDev/agent-shim/commit/da67a89ada1c97c9fb8e5f45f506b3272e2b53f7))

## [9.2.0](https://github.com/ExaDev/agent-shim/compare/v9.1.0...v9.2.0) (2026-10-09)

### Features

* let pool and routing conditions read the extra-usage allowance ([693af88](https://github.com/ExaDev/agent-shim/commit/693af88ebd96c57fa9918f1609e106b06ff2549f))
* read, show and rank on the extra-usage meter of an account with no plan windows ([6650dd7](https://github.com/ExaDev/agent-shim/commit/6650dd7da72b409e2a4bd9b86114551b5d190950))

### Bug Fixes

* stop probing the usage endpoint for an account metered only by extra usage ([920ddb5](https://github.com/ExaDev/agent-shim/commit/920ddb53545e3b9fedba152e1c5b662aa71ca279))

## [9.1.0](https://github.com/ExaDev/agent-shim/compare/v9.0.0...v9.1.0) (2026-10-08)

### Features

* export PoolGraphError so an embedder can catch what poolIdentities throws ([e35571a](https://github.com/ExaDev/agent-shim/commit/e35571af67f296aef4b41c91b697eecce6072c6a)), closes [#304](https://github.com/ExaDev/agent-shim/issues/304)

## [9.0.0](https://github.com/ExaDev/agent-shim/compare/v8.44.0...v9.0.0) (2026-10-08)

### ⚠ BREAKING CHANGES

* keep headroom state in one unversioned file, migrated in place

### Features

* keep headroom state in one unversioned file, migrated in place ([bc62a34](https://github.com/ExaDev/agent-shim/commit/bc62a34c7851bb0ae94e50ab9d89083d4a46185a))

### Bug Fixes

* pin the doctor's legacy resolution and tidy the state doc comments ([2e0d39c](https://github.com/ExaDev/agent-shim/commit/2e0d39c98f8a3ce004e63c1c7958d9897946ca99))
* report the TCP-port era's state as claimable and cover the legacy wiring ([19308b6](https://github.com/ExaDev/agent-shim/commit/19308b675296b6a16a2473b396b4b3f51d4ecad1))

### Tests

* make a swapped state pair observable and tidy the last notes ([ac8dfb8](https://github.com/ExaDev/agent-shim/commit/ac8dfb8cbec187f0f63b09fc33db0a7ad8139ddc))

## [8.44.0](https://github.com/ExaDev/agent-shim/compare/v8.43.0...v8.44.0) (2026-10-08)

### Features

* turn the front door over when the installed binary changes ([f4c0af7](https://github.com/ExaDev/agent-shim/commit/f4c0af726f2c47c5c1b9dbc371ff0306cc1fc14e))

### Bug Fixes

* prefer the agent-shim sibling only when it exists ([08484d4](https://github.com/ExaDev/agent-shim/commit/08484d4be0318a4aac4beb09512f9e6414ee5058))
* watch the installed agent-shim entry, not the door's own exec'd path ([414851a](https://github.com/ExaDev/agent-shim/commit/414851a756770f38122d1bd71b8da15009815f17))

### Documentation

* correct the idle-only layouts and the no-sibling fallback wording ([d3e6cb3](https://github.com/ExaDev/agent-shim/commit/d3e6cb3c219a93478a1c0ace5ec785bdd17721f0))
* scope the idle-only reason to the entry the update ran through ([1f2074c](https://github.com/ExaDev/agent-shim/commit/1f2074cd5bf3fd67c968b90b86a9e84edb18f6c8))

## [8.43.0](https://github.com/ExaDev/agent-shim/compare/v8.42.0...v8.43.0) (2026-10-08)

### Features

* refresh the selected pool's stale usage before a library launch picks ([14951c3](https://github.com/ExaDev/agent-shim/commit/14951c3e9102a3621faaecbe494b4e8f35e49907))
* run a launch end to end over the real ports and return the exit code ([73fad6b](https://github.com/ExaDev/agent-shim/commit/73fad6b070aa4bf52adf3e9cd9308b4ab52a1171))

### Code Refactoring

* run a launch plan's child in one function that returns its exit code ([20c7945](https://github.com/ExaDev/agent-shim/commit/20c7945c4e884b3d8d5ed19f31d1f63d1cf84879))

### Documentation

* describe the pool usage refresh and the SDK stand-in for bundlers ([681b70e](https://github.com/ExaDev/agent-shim/commit/681b70e809aaac7390dcb868fc55b05dc7c9afae))
* list runClaudeLaunch and runLaunchPlan in the library surface ([e90fbd8](https://github.com/ExaDev/agent-shim/commit/e90fbd81d8da4204ac6cfc697791813db5f28863))

### Tests

* give the recorded launch plan the decision a plan now carries ([caaa6c9](https://github.com/ExaDev/agent-shim/commit/caaa6c9f2357beda511cb515449fac94fae42ae7))

## [8.42.0](https://github.com/ExaDev/agent-shim/compare/v8.41.0...v8.42.0) (2026-10-08)

### Features

* open the door's whole typed API client from the state root ([6a6a8d0](https://github.com/ExaDev/agent-shim/commit/6a6a8d0a386e6fcf742bdb33f2b4fe3b0bd07ff2))

### Code Refactoring

* read the serving door's control material in a library module ([290dbb2](https://github.com/ExaDev/agent-shim/commit/290dbb2f98c990cc7e24d20eeb7d0f5a46310909))

### Documentation

* describe frontDoorApiFromState in the library surface ([7293fe2](https://github.com/ExaDev/agent-shim/commit/7293fe2165bd51ad8089dcd9c5864c846064d7d5))

## [8.41.0](https://github.com/ExaDev/agent-shim/compare/v8.40.0...v8.41.0) (2026-10-08)

### Features

* export resolveLaunchSelection, the identity and profile a directory resolves to ([025eeed](https://github.com/ExaDev/agent-shim/commit/025eeed05789048a9fe9c004fc7c6249f3f19b1a))

### Code Refactoring

* take the identity and profile decision out of check ([7c48bb7](https://github.com/ExaDev/agent-shim/commit/7c48bb7d5145959f7d57a56ce3989060fcfca783))

### Documentation

* describe resolveLaunchSelection in the library surface ([785f12b](https://github.com/ExaDev/agent-shim/commit/785f12be55c1bd177e0858f494ad21a5e218de23))

## [8.40.0](https://github.com/ExaDev/agent-shim/compare/v8.39.0...v8.40.0) (2026-10-08)

### Features

* list the concrete identities a pool can launch as ([44d9461](https://github.com/ExaDev/agent-shim/commit/44d946137817fe2046ae857cf40fbed8dab7e8ca))
* report what a launch resolved to on the launch plan ([9f944de](https://github.com/ExaDev/agent-shim/commit/9f944de34844ad1e364ea681601f63a702910388))

### Documentation

* list poolIdentities and the launch decision in the library surface ([7f9fe35](https://github.com/ExaDev/agent-shim/commit/7f9fe35695026080ff0ad3d304451eb1413e9f5a))

## [8.39.0](https://github.com/ExaDev/agent-shim/compare/v8.38.1...v8.39.0) (2026-10-08)

### Features

* export the path of the package's own command line bundle ([8462a5c](https://github.com/ExaDev/agent-shim/commit/8462a5cf9c4fdd1083fa6d1351bd0bfb5177a7bc))
* start a launch's daemons through the package's own CLI by default ([1eabb13](https://github.com/ExaDev/agent-shim/commit/1eabb138520f4965367975876fe4e9fe8593544f))

### Build System

* record each library file's directory and check it finds the built CLI ([84869fc](https://github.com/ExaDev/agent-shim/commit/84869fc83748248cc03bd2f467e94957fc3c9f3a))

## [8.38.1](https://github.com/ExaDev/agent-shim/compare/v8.38.0...v8.38.1) (2026-10-08)

### Documentation

* name only the genuinely CLI-only parts as not in the library ([5473dd6](https://github.com/ExaDev/agent-shim/commit/5473dd68315785ca9e386b11ae793e43b76035ca))

## [8.38.0](https://github.com/ExaDev/agent-shim/compare/v8.37.0...v8.38.0) (2026-10-08)

### Features

* **usage:** refresh stale Anthropic usage before ranking a pool ([8e6beba](https://github.com/ExaDev/agent-shim/commit/8e6bebaa6fc749b58bafbfaf1081fe7187eaf34d))

### Build System

* bundle the Agent SDK into the CommonJS build ([860eef1](https://github.com/ExaDev/agent-shim/commit/860eef122bdbb44823aab341a47533d77b1fdf82))

## [8.37.0](https://github.com/ExaDev/agent-shim/compare/v8.36.0...v8.37.0) (2026-10-07)

### Features

* add tools, thinking and max_tokens as route predicates ([8e13978](https://github.com/ExaDev/agent-shim/commit/8e13978a1aefbe5f342cf7dae1615d97af73571d))

### Documentation

* name the pool and request facts in the conditions row ([bdbbb01](https://github.com/ExaDev/agent-shim/commit/bdbbb01a8f4efc936f84a6345d830831546e8593))

## [8.36.0](https://github.com/ExaDev/agent-shim/compare/v8.35.0...v8.36.0) (2026-10-07)

### Features

* complete per-request routing with image predicates, quota fallback and model rewriting ([b682304](https://github.com/ExaDev/agent-shim/commit/b68230450739dc1fb7e9c266fbfed237b8507a2e))

## [8.35.0](https://github.com/ExaDev/agent-shim/compare/v8.34.0...v8.35.0) (2026-10-07)

### Features

* route requests to a provider by the model they ask for ([f30cb06](https://github.com/ExaDev/agent-shim/commit/f30cb0622fd96f5bf7514f231ffcb6c3d22e13bb))

## [8.34.0](https://github.com/ExaDev/agent-shim/compare/v8.33.0...v8.34.0) (2026-10-07)

### Features

* drive pool member selection with when conditions ([b7263b5](https://github.com/ExaDev/agent-shim/commit/b7263b568ecf8dab51bb82dc0ff51f9dc84ff8c6))
* let a pool member entry carry a when condition ([33b03a4](https://github.com/ExaDev/agent-shim/commit/33b03a4968c6fec8cfb8746ae66764aebf46cd5b)), references [#177](https://github.com/ExaDev/agent-shim/issues/177)

## [8.33.0](https://github.com/ExaDev/agent-shim/compare/v8.32.0...v8.33.0) (2026-10-07)

### Features

* evaluate when conditions as trilean predicates ([aa201d6](https://github.com/ExaDev/agent-shim/commit/aa201d6b822fd29fb249d04944b3a85cc2047528))

## [8.32.0](https://github.com/ExaDev/agent-shim/compare/v8.31.0...v8.32.0) (2026-10-07)

### Features

* re-rank the pool at resume and continue, with stickiness that yields ([aa7b45b](https://github.com/ExaDev/agent-shim/commit/aa7b45b788e61536c5cc451027db3e7043cfe615))

## [8.31.0](https://github.com/ExaDev/agent-shim/compare/v8.30.0...v8.31.0) (2026-10-07)

### Features

* publish quota, door-health and expiring-quota events on the door's backbone ([30b1898](https://github.com/ExaDev/agent-shim/commit/30b18986b036355e7c7fda68501e7df9c5eb0558))

### Code Refactoring

* keep the seven-day window span module-private ([3f71f1e](https://github.com/ExaDev/agent-shim/commit/3f71f1e481e85849ac9cc2956521fa8829b8a1d6))

## [8.30.0](https://github.com/ExaDev/agent-shim/compare/v8.29.0...v8.30.0) (2026-10-07)

### Features

* serve the ranked pool pick on the door's typed API ([74e75fd](https://github.com/ExaDev/agent-shim/commit/74e75fdba931bc4c5faa4b65577af1f5fe8f9b46))

## [8.29.0](https://github.com/ExaDev/agent-shim/compare/v8.28.0...v8.29.0) (2026-10-07)

### Features

* serve the typed door API as REST with an OpenAPI document ([6bf9d55](https://github.com/ExaDev/agent-shim/commit/6bf9d55022560fb667cf03198c711d230f836f04))

### Code Refactoring

* keep the doc path and bearer reader module-private ([811ce9c](https://github.com/ExaDev/agent-shim/commit/811ce9c9a038a98b9c2ead2b85d990b0da9cd1da))

## [8.28.0](https://github.com/ExaDev/agent-shim/compare/v8.27.1...v8.28.0) (2026-10-07)

### Features

* **rig:** add the OAuth-capable MCP server the MCP OAuth proof needs ([e2766e9](https://github.com/ExaDev/agent-shim/commit/e2766e9c908cb97bc24f6404c8e7e2563a7e6408)), references [#272](https://github.com/ExaDev/agent-shim/issues/272)
* **rig:** drive the MCP OAuth walk from the mock provider ([a4fb15e](https://github.com/ExaDev/agent-shim/commit/a4fb15e634bbad7bf0e2dbbd0613d7d5de20a8d1))

### Documentation

* describe the MCP OAuth proof on the interception rig ([65b9c61](https://github.com/ExaDev/agent-shim/commit/65b9c612b51ceb19cf0a2ca0c69649df552c6c72)), references [#271](https://github.com/ExaDev/agent-shim/issues/271)

## [8.27.1](https://github.com/ExaDev/agent-shim/compare/v8.27.0...v8.27.1) (2026-10-07)

### Bug Fixes

* **launcher:** exempt loopback from the door's proxy via NO_PROXY ([e0c1cf4](https://github.com/ExaDev/agent-shim/commit/e0c1cf4f2b7b85b1fb3834974134d17ad3569779)), closes [#271](https://github.com/ExaDev/agent-shim/issues/271)

## [8.27.0](https://github.com/ExaDev/agent-shim/compare/v8.26.0...v8.27.0) (2026-10-06)

### Features

* **rc:** key self-hosted event logs by conversation above cse sessions ([1111f81](https://github.com/ExaDev/agent-shim/commit/1111f81d2663ca566684676620e7dd0fcbbe764b)), references [#238](https://github.com/ExaDev/agent-shim/issues/238) [#238](https://github.com/ExaDev/agent-shim/issues/238) [#260](https://github.com/ExaDev/agent-shim/issues/260)

### Bug Fixes

* **rc:** keep the split self-host modules' own vocabulary private ([915503c](https://github.com/ExaDev/agent-shim/commit/915503ca386e9ca2597d5327c569ca3c82d71ffc))

## [8.26.0](https://github.com/ExaDev/agent-shim/compare/v8.25.0...v8.26.0) (2026-10-06)

### Features

* **rc:** serve live rate_limit_event envelopes as a real-time usage source ([b4593de](https://github.com/ExaDev/agent-shim/commit/b4593de514d7867383c025ad3adf3860d35d2588))

## [8.25.0](https://github.com/ExaDev/agent-shim/compare/v8.24.0...v8.25.0) (2026-10-06)

### Features

* **rc:** serve every undriven Remote Control endpoint on the door ([08be766](https://github.com/ExaDev/agent-shim/commit/08be7665b811bc8dbf213ab7a549174187a101ff))

## [8.24.0](https://github.com/ExaDev/agent-shim/compare/v8.23.0...v8.24.0) (2026-10-06)

### Features

* **rc:** send every remaining SDK control verb as a door client-half write ([ddb3901](https://github.com/ExaDev/agent-shim/commit/ddb39017fe84b7f09662b046f831d88c87be8df5))

### Code Refactoring

* **rc:** inline the detail and encoding enum schemas into their inputs ([65cef8f](https://github.com/ExaDev/agent-shim/commit/65cef8f58cf115d973c654bf5c0c2163e0503372))

## [8.23.0](https://github.com/ExaDev/agent-shim/compare/v8.22.0...v8.23.0) (2026-10-06)

### Features

* **update:** config-gated automatic update check and background apply at launch ([40df4c5](https://github.com/ExaDev/agent-shim/commit/40df4c5d2e33630f21a8fd719538bfc097b53464))

## [8.22.0](https://github.com/ExaDev/agent-shim/compare/v8.21.1...v8.22.0) (2026-10-06)

### Features

* **cli:** add agent-shim update to install the newest release binary ([f2121fe](https://github.com/ExaDev/agent-shim/commit/f2121feb1e44e02127ec6b36607620683fc90db2))

## [8.21.1](https://github.com/ExaDev/agent-shim/compare/v8.21.0...v8.21.1) (2026-10-06)

### Bug Fixes

* **rc:** name the presentation's shape in the self-host refusal ([9d192c7](https://github.com/ExaDev/agent-shim/commit/9d192c7df5b390c026180c0d6771dc1b625535e0)), references [#264](https://github.com/ExaDev/agent-shim/issues/264)

## [8.21.0](https://github.com/ExaDev/agent-shim/compare/v8.20.2...v8.21.0) (2026-10-06)

### Features

* **rc:** serve the worker's web-fetch and web-search proxies on the self-hosted surface ([f3ed737](https://github.com/ExaDev/agent-shim/commit/f3ed7375c4436f1e630a63b397b8a97ddc0de943))

### Bug Fixes

* **rc:** accept the CLI's real web-proxy credential and drive the fetch proof on the rig ([c01f5a3](https://github.com/ExaDev/agent-shim/commit/c01f5a3d5814f187e4bde3b6f99ed3d4f6a339bb))

## [8.20.2](https://github.com/ExaDev/agent-shim/compare/v8.20.1...v8.20.2) (2026-10-06)

### Bug Fixes

* **frontdoor:** attribute headroom traffic with the launch session id ([8b0c970](https://github.com/ExaDev/agent-shim/commit/8b0c97027b3fa1f9dd0aebdba9a7ea17b51239bb))

## [8.20.1](https://github.com/ExaDev/agent-shim/compare/v8.20.0...v8.20.1) (2026-10-06)

### Bug Fixes

* **rule:** accept a pool selector as a directory rule's identity ([658dfe1](https://github.com/ExaDev/agent-shim/commit/658dfe1cb3471bc3be7eecad3daa4e75ad282bf2))

## [8.20.0](https://github.com/ExaDev/agent-shim/compare/v8.19.0...v8.20.0) (2026-10-06)

### Features

* **pool:** let a pool nest another pool as a member, evaluated with its own policy ([3fcd626](https://github.com/ExaDev/agent-shim/commit/3fcd626aa00b2a45ad56df7ca53844a5babd3664))
* **pool:** rank pool members in listed order as a preference mode ([5f985a2](https://github.com/ExaDev/agent-shim/commit/5f985a271cdd66ecc4d6863ba5dc32aeb8b858c9))

### Code Refactoring

* **pool:** keep the member and preference schemas module-local ([982da05](https://github.com/ExaDev/agent-shim/commit/982da05915c038b4ecfa789f330bdb58930bc138))

## [8.19.0](https://github.com/ExaDev/agent-shim/compare/v8.18.0...v8.19.0) (2026-10-06)

### Features

* **rig:** let the mock provider dump request bodies and drive the tool-search flow ([30ab0f6](https://github.com/ExaDev/agent-shim/commit/30ab0f6928369ced6275dc92dc8629db46d7883c)), references [#226](https://github.com/ExaDev/agent-shim/issues/226)

## [8.18.0](https://github.com/ExaDev/agent-shim/compare/v8.17.1...v8.18.0) (2026-10-06)

### Features

* **launcher:** route provider sessions through the door's OAuth path ([89ceef3](https://github.com/ExaDev/agent-shim/commit/89ceef3fa634e213084aaf495c81c21708e3292a))
* **rig:** add the mock provider the self-hosted Remote Control proof needs ([30e5f1e](https://github.com/ExaDev/agent-shim/commit/30e5f1ed8cde0503293f3fe413de3a16656aca9d))

### Bug Fixes

* **frontdoor:** attach an http provider's own credential at its route ([b64de52](https://github.com/ExaDev/agent-shim/commit/b64de527405f9117342891d6c695e7220065dd9a))

### Documentation

* describe the OAuth-shaped provider session and its door-attached credential ([03551dc](https://github.com/ExaDev/agent-shim/commit/03551dc6e9acde74753a591c08715b7bc0c1ce7d))
* **frontdoor:** keep the credential-attach comment honest about the launcher ([53fc319](https://github.com/ExaDev/agent-shim/commit/53fc319ea24e46df71539dae88fd8cb479a3ae61))
* **launcher:** drop the stale base URL sentence from buildEnv's contract ([cde2292](https://github.com/ExaDev/agent-shim/commit/cde22928ed8c5cdd218cf7e7bc538dca223f628f))

## [8.17.1](https://github.com/ExaDev/agent-shim/compare/v8.17.0...v8.17.1) (2026-10-05)

### Bug Fixes

* **frontdoor:** make the web client's door-state indicator truthful ([146eb20](https://github.com/ExaDev/agent-shim/commit/146eb20027381696bd5a1e68194b884870edbce7))

## [8.17.0](https://github.com/ExaDev/agent-shim/compare/v8.16.0...v8.17.0) (2026-10-05)

### Features

* **frontdoor:** let the listener serve several pre-pipeline API surfaces ([4a3ac24](https://github.com/ExaDev/agent-shim/commit/4a3ac2451f3fb0b0d85fe8ca47af5e83382ac8e7))
* **frontdoor:** serve the self-hosted Remote Control web client ([ddd8cb9](https://github.com/ExaDev/agent-shim/commit/ddd8cb97b573983959bc47a6d561fb4fe1cab43d)), closes [#249](https://github.com/ExaDev/agent-shim/issues/249)

### Documentation

* describe the self-hosted Remote Control web client ([de9aeba](https://github.com/ExaDev/agent-shim/commit/de9aebaa19ddce43296f5e4a4d4c7d918e49268e))

## [8.16.0](https://github.com/ExaDev/agent-shim/compare/v8.15.0...v8.16.0) (2026-10-05)

### Features

* **codex:** add codex login and logout and report the sign-in in codex status ([30916e7](https://github.com/ExaDev/agent-shim/commit/30916e7e28ce4eba6b718c0552645c328304e59d))
* **codex:** add the Sign in with ChatGPT protocol and grant store ([cf8d73b](https://github.com/ExaDev/agent-shim/commit/cf8d73bcb147f83517adaa4a45c843516f2cefb0))
* **codex:** choose a codex provider's login and upstream per provider ([a2003cc](https://github.com/ExaDev/agent-shim/commit/a2003cc58e479f3de313ce1a8d7fbdf9ee85f5d1))
* **codex:** set a provider's login from the CLI and warn in doctor when no sign-in exists ([77b9aad](https://github.com/ExaDev/agent-shim/commit/77b9aad479ef44d8e0517f8670d41aaa993c9815))
* **frontdoor:** generalise the door's event fan-out into an event backbone ([1cd97e7](https://github.com/ExaDev/agent-shim/commit/1cd97e709b7e5f828d2f5d792f5d74b98e8d58a2))

### Bug Fixes

* **codex:** follow the Sign in with ChatGPT SDK's registration behaviour ([7706d1d](https://github.com/ExaDev/agent-shim/commit/7706d1dc9549e62ec68a67a50fa64be1229684f5))

### Documentation

* describe Sign in with ChatGPT as a codex provider login ([1ae85f8](https://github.com/ExaDev/agent-shim/commit/1ae85f8e65f5000c7cebadd0277b669912b557f9))
* mark the chatgpt-sign-in login experimental ([a95df2b](https://github.com/ExaDev/agent-shim/commit/a95df2b2ee1179e3e7f523c0fdd428e56fd970d7))
* note that a managed ChatGPT workspace can refuse the Sign in with ChatGPT consent ([d6e1541](https://github.com/ExaDev/agent-shim/commit/d6e1541ec223063eba661049e0829f5d1f083c4a))

### Tests

* pass the sign-in file to the e2e route ports and scope the sign-in doctor findings ([b147e09](https://github.com/ExaDev/agent-shim/commit/b147e09329057002ee04e1580f4fc2ac36c5e8ac))

## [8.15.0](https://github.com/ExaDev/agent-shim/compare/v8.14.1...v8.15.0) (2026-10-05)

### Features

* **check:** define the report's JSON form as a Zod schema ([9a7c775](https://github.com/ExaDev/agent-shim/commit/9a7c775a52a7e6faeace7640c2f994d9e973dcd1))
* **frontdoor:** serve the door's control plane on the typed API mount ([d6cc022](https://github.com/ExaDev/agent-shim/commit/d6cc0225a53806172d444ca86545c98b08903ae5))

### Code Refactoring

* **report:** derive the report vocabularies from shared const arrays ([04140a7](https://github.com/ExaDev/agent-shim/commit/04140a711bb52455fc7c390532b7d565307ae2f3))

### Documentation

* **frontdoor:** document the door's control plane ([ef1d2b9](https://github.com/ExaDev/agent-shim/commit/ef1d2b9aa663487cb5d58202ed2aa30289cc1c53))

## [8.14.1](https://github.com/ExaDev/agent-shim/compare/v8.14.0...v8.14.1) (2026-10-05)

### Bug Fixes

* **frontdoor:** close the RC stream hub when the supervisor stops ([20f14ea](https://github.com/ExaDev/agent-shim/commit/20f14ea5fe74efc4bcc32113adb239d05bf82ddd)), closes [#243](https://github.com/ExaDev/agent-shim/issues/243)

### Tests

* give every test and hook a hang-guard timeout sized for a loaded machine ([7e097ce](https://github.com/ExaDev/agent-shim/commit/7e097cee1da283c13a077ca3c9cbce67e0366036))
* keep the latency and walk-policy tests valid on a loaded machine ([c42573b](https://github.com/ExaDev/agent-shim/commit/c42573bfc44f6d793ad492b12bc78b24318eff65))
* remove the fixed pauses from the detach and streaming tests ([9071e63](https://github.com/ExaDev/agent-shim/commit/9071e63300ff4679ce1449688b077045b3a2d5d1))

## [8.14.0](https://github.com/ExaDev/agent-shim/compare/v8.13.0...v8.14.0) (2026-10-05)

### Features

* **frontdoor:** persist the RC stream hub's sequence cursor beside the credential ([72f55e5](https://github.com/ExaDev/agent-shim/commit/72f55e570711714e4ca03a9a9ba5db0510ac6da4)), references [#238](https://github.com/ExaDev/agent-shim/issues/238)

## [8.13.0](https://github.com/ExaDev/agent-shim/compare/v8.12.0...v8.13.0) (2026-10-05)

### Features

* **library:** export runLauncher and spawnClaude so launching is one call ([a302af6](https://github.com/ExaDev/agent-shim/commit/a302af6a24d10b25b01acfa9ca48b5c5e2ea9d68))

### Documentation

* **library:** name the launch spawn exports' ordering guarantee ([885af3e](https://github.com/ExaDev/agent-shim/commit/885af3e93a27dd4fa72b1c58c632040da811e0ca))

## [8.12.0](https://github.com/ExaDev/agent-shim/compare/v8.11.3...v8.12.0) (2026-10-05)

### Features

* **frontdoor:** answer the CLI's startup token validation locally ([944759b](https://github.com/ExaDev/agent-shim/commit/944759b53a985bd1adabcf46d0663b2faad2bd7a))
* **frontdoor:** mint the local credential and wire the door's self-hosted mode ([79d6852](https://github.com/ExaDev/agent-shim/commit/79d68529bd060a3139f01addeec4f520a5204402))
* **frontdoor:** serve the Remote Control session family on the door itself ([1e454d4](https://github.com/ExaDev/agent-shim/commit/1e454d478bb414acf9d97342e02e6676cd1d021f))

### Bug Fixes

* **frontdoor:** read the worker state from the field the CLI sends ([99741f7](https://github.com/ExaDev/agent-shim/commit/99741f7d566a4ece28e930a6240550f114b51790))

### Documentation

* describe the self-hosted proof on the interception rig ([11e25ab](https://github.com/ExaDev/agent-shim/commit/11e25abd93ab6e672e1ca8a9c6d066a8459ae7de))

### Tests

* **frontdoor:** cover the self-hosted surface and its end-to-end assembly ([a968615](https://github.com/ExaDev/agent-shim/commit/a968615738212c8b4f104a164948ac24e40016f7))

## [8.11.3](https://github.com/ExaDev/agent-shim/compare/v8.11.2...v8.11.3) (2026-10-05)

### Documentation

* name the eager tool loading every provider session gets, and the env-block lever ([c2bccf5](https://github.com/ExaDev/agent-shim/commit/c2bccf58a7aed74e928e9edf211df9e6fb75b8db))

## [8.11.2](https://github.com/ExaDev/agent-shim/compare/v8.11.1...v8.11.2) (2026-10-05)

### Documentation

* state the terms position of the Codex login translation ([6dadbf6](https://github.com/ExaDev/agent-shim/commit/6dadbf6ce34e4c85bd36deebd40b8a18556eb34e))

## [8.11.1](https://github.com/ExaDev/agent-shim/compare/v8.11.0...v8.11.1) (2026-10-05)

### Code Refactoring

* **frontdoor:** inject the source-port range into the exempt dials ([8c4ea4d](https://github.com/ExaDev/agent-shim/commit/8c4ea4d82a4558dedb7e116dc85ffb28b43feb8c))

## [8.11.0](https://github.com/ExaDev/agent-shim/compare/v8.10.0...v8.11.0) (2026-10-05)

### Features

* **frontdoor:** log the RC stream attachment's lifecycle ([cb10beb](https://github.com/ExaDev/agent-shim/commit/cb10bebbeae0b907bb2c2757286c377773e81be5))

### Bug Fixes

* **frontdoor:** persist the Remote Control client credential across door generations ([1d2289b](https://github.com/ExaDev/agent-shim/commit/1d2289b3daf2e767767372bf88602a3cfab6afb5))

## [8.10.0](https://github.com/ExaDev/agent-shim/compare/v8.9.0...v8.10.0) (2026-10-05)

### Features

* **check:** report the Claude Code version and warn about a pin that is not installed ([44ce129](https://github.com/ExaDev/agent-shim/commit/44ce129061b91e0a23301dd0ea903dd8904a35fd))
* **launcher:** pin the Claude Code version a launch runs ([577924f](https://github.com/ExaDev/agent-shim/commit/577924f7c0ccb70a7853668d48d557afd0378b3c))

### Documentation

* describe pinning the Claude Code version ([5c9d1e3](https://github.com/ExaDev/agent-shim/commit/5c9d1e3451479ae77df47e13b11288f96b3c07ba))

### Tests

* **frontdoor:** treat an already-bound reserved port as held ([7fb2600](https://github.com/ExaDev/agent-shim/commit/7fb260042181df7ee5f2fdd3c35d671eef6e53cf))

## [8.9.0](https://github.com/ExaDev/agent-shim/compare/v8.8.0...v8.9.0) (2026-10-05)

### Features

* **frontdoor:** hold the Remote Control client read stream and serve its operations as a typed oRPC API ([22b4fd0](https://github.com/ExaDev/agent-shim/commit/22b4fd060146f16db28b31551ad5883d40c90b63)), references [#206](https://github.com/ExaDev/agent-shim/issues/206)
* **launcher:** add --native to run the real claude with nothing from agent-shim applied ([66bfdd9](https://github.com/ExaDev/agent-shim/commit/66bfdd99599987fd2e0fd55d9cec683aeaefbd42))

## [8.8.0](https://github.com/ExaDev/agent-shim/compare/v8.7.0...v8.8.0) (2026-10-05)

### Features

* **library:** export the pool ranking, effectiveWindow and the condition evaluator ([3677a5f](https://github.com/ExaDev/agent-shim/commit/3677a5fdbc83b3d81ae382320a4096336276baa4))

### Bug Fixes

* **frontdoor:** dial a tap session's upstream through the bounded reserved dial ([c595c35](https://github.com/ExaDev/agent-shim/commit/c595c35bec77a1c7c315df30a0bb569d71bc8276))

### Code Refactoring

* **usage:** define the pool pick report and plan class as schemas ([24efbfc](https://github.com/ExaDev/agent-shim/commit/24efbfc11a62c4c892e562346fc22e289d4512ed))

## [8.7.0](https://github.com/ExaDev/agent-shim/compare/v8.6.0...v8.7.0) (2026-10-05)

### Features

* **check:** show the age of a cached credential in check and doctor ([0e9bad5](https://github.com/ExaDev/agent-shim/commit/0e9bad52a8caca20acc4b472306ab28ca6ad7963))

## [8.6.0](https://github.com/ExaDev/agent-shim/compare/v8.5.6...v8.6.0) (2026-10-04)

### Features

* **frontdoor:** send the client half's own control requests into a session ([ecbc27b](https://github.com/ExaDev/agent-shim/commit/ecbc27bd396456c2d9bcace152d97ee0d4ca4253))

### Tests

* **frontdoor:** bound the hop's added latency floor, not its median difference ([9195503](https://github.com/ExaDev/agent-shim/commit/9195503e5167e4d2c5a791ad2f13d821a9e834f7))

## [8.5.6](https://github.com/ExaDev/agent-shim/compare/v8.5.5...v8.5.6) (2026-10-04)

### Bug Fixes

* print the agent-shim prefix once on a door or headroom start failure ([6dd825b](https://github.com/ExaDev/agent-shim/commit/6dd825bc1f4df2a5467a949161fb75378487a937))

## [8.5.5](https://github.com/ExaDev/agent-shim/compare/v8.5.4...v8.5.5) (2026-10-04)

### Bug Fixes

* **frontdoor:** read a sequence number the API returns as a JSON string ([9ffe00d](https://github.com/ExaDev/agent-shim/commit/9ffe00dc6043e3293b625f8f7556caba36c3ef23))

## [8.5.4](https://github.com/ExaDev/agent-shim/compare/v8.5.3...v8.5.4) (2026-10-04)

### Bug Fixes

* **frontdoor:** replace the state file atomically ([43309a4](https://github.com/ExaDev/agent-shim/commit/43309a4317e1693920eb70aed9b72374c184548a))
* **headroom:** do not register a provider launch against a daemon that predates its allowlist ([375389e](https://github.com/ExaDev/agent-shim/commit/375389e75319e7f10a0f5ebad5a435052c28877a))

## [8.5.3](https://github.com/ExaDev/agent-shim/compare/v8.5.2...v8.5.3) (2026-10-04)

### Bug Fixes

* **frontdoor:** keep the worker JWT from displacing the OAuth injection credential ([10264c1](https://github.com/ExaDev/agent-shim/commit/10264c126e63db0e0a0eef3f4e595b6d89981ded))

### Tests

* **frontdoor:** keep fake bearers under the redaction filter's threshold ([c4d8af1](https://github.com/ExaDev/agent-shim/commit/c4d8af162d43ca6e5fbadf6c936f8fdba1233ed2))

## [8.5.2](https://github.com/ExaDev/agent-shim/compare/v8.5.1...v8.5.2) (2026-10-04)

### Bug Fixes

* **discovery:** accept a foreign claude sharing agent-shim's own bin directory ([ec6c183](https://github.com/ExaDev/agent-shim/commit/ec6c183e92a0f303194aca39975886b137ef8cc5)), references [#188](https://github.com/ExaDev/agent-shim/issues/188)

## [8.5.1](https://github.com/ExaDev/agent-shim/compare/v8.5.0...v8.5.1) (2026-10-04)

### Bug Fixes

* **frontdoor:** check a failed resolve before reading its addresses ([f4bb6fd](https://github.com/ExaDev/agent-shim/commit/f4bb6fdf6dbcf8a130b07d15b9110b093330cae0))
* **frontdoor:** retry an exempt dial's held reserved port on the next of the range ([3e957b6](https://github.com/ExaDev/agent-shim/commit/3e957b6e71ab64b2da8e11e9c455058f20612646))

## [8.5.0](https://github.com/ExaDev/agent-shim/compare/v8.4.1...v8.5.0) (2026-10-04)

### Features

* **scripts:** add a harness that replays transcripts through scratch headroom daemons ([fb8e076](https://github.com/ExaDev/agent-shim/commit/fb8e07656a7cff3c35dcb6a305c6caeb52c222f5))
* **scripts:** add the pure core of a headroom measurement harness ([94d94bf](https://github.com/ExaDev/agent-shim/commit/94d94bff7807c9cb7232114050789ebccc4234cb))
* **scripts:** select measurement variants by repeatable --variant and add token-mode combinations ([54c6516](https://github.com/ExaDev/agent-shim/commit/54c6516e07d706f49e847809c3e1d3db80e05fec))

### Documentation

* describe how headroom's transforms are measured ([ec466f7](https://github.com/ExaDev/agent-shim/commit/ec466f799e5a779541f87145ed51a838a1d2992c))

## [8.4.1](https://github.com/ExaDev/agent-shim/compare/v8.4.0...v8.4.1) (2026-10-04)

### Bug Fixes

* **headroom:** start the daemon with its local rate limiter off ([d56306d](https://github.com/ExaDev/agent-shim/commit/d56306d3a367afebcf2911644d7ea21cc8c26f3e))

## [8.4.0](https://github.com/ExaDev/agent-shim/compare/v8.3.0...v8.4.0) (2026-10-04)

### Features

* **frontdoor:** observe and answer Remote Control control requests ([87ffcd5](https://github.com/ExaDev/agent-shim/commit/87ffcd57335e78f72f22ed7cda85ae3d4c3a37de))

### Documentation

* **cli-reference:** list the frontdoor rc verbs in the full command list ([957c419](https://github.com/ExaDev/agent-shim/commit/957c4197c62c80e31a2aea458f9ae02bf0d638c0)), references [#136](https://github.com/ExaDev/agent-shim/issues/136)

## [8.3.0](https://github.com/ExaDev/agent-shim/compare/v8.2.0...v8.3.0) (2026-10-04)

### Features

* **frontdoor:** expose Remote Control sessions over the frontdoor rc verbs ([5a095f5](https://github.com/ExaDev/agent-shim/commit/5a095f54088d423a027c5a0f954226d181bda820))
* **frontdoor:** track Remote Control sessions and inject prompts as the client half ([3bc279e](https://github.com/ExaDev/agent-shim/commit/3bc279e94aebe8890860824e6eed479d3f93fe0e))

## [8.2.0](https://github.com/ExaDev/agent-shim/compare/v8.1.0...v8.2.0) (2026-10-04)

### Features

* **scripts:** add a door mode to the RC interception rig ([dbac8ac](https://github.com/ExaDev/agent-shim/commit/dbac8acc026bc058381a8e52f3b4438c6850ade7))

## [8.1.0](https://github.com/ExaDev/agent-shim/compare/v8.0.2...v8.1.0) (2026-10-04)

### Features

* **scripts:** codify the RC interception rig as a bring-up script ([49a4da5](https://github.com/ExaDev/agent-shim/commit/49a4da50bc08baca397b5b6b5fd1cd3fd377e80e)), closes [#184](https://github.com/ExaDev/agent-shim/issues/184), references [#136](https://github.com/ExaDev/agent-shim/issues/136) [#137](https://github.com/ExaDev/agent-shim/issues/137) [#182](https://github.com/ExaDev/agent-shim/issues/182)

## [8.0.2](https://github.com/ExaDev/agent-shim/compare/v8.0.1...v8.0.2) (2026-10-04)

### Bug Fixes

* **frontdoor:** terminate the transparent surface per host keyed on SNI ([07618a4](https://github.com/ExaDev/agent-shim/commit/07618a462c8c3a9b958dc5e7e6394cd08b6bd2c9))

### Documentation

* **frontdoor:** describe the connect surface's per-host termination ([b159d02](https://github.com/ExaDev/agent-shim/commit/b159d0215aaccc042ab35d8570dce2ab84529e40))

## [8.0.1](https://github.com/ExaDev/agent-shim/compare/v8.0.0...v8.0.1) (2026-10-04)

### Bug Fixes

* **headroom:** hand headroom the door's CA by path through HEADROOM_CA_BUNDLE ([f3028d2](https://github.com/ExaDev/agent-shim/commit/f3028d2ffa86ad5fc9458b4bc71682c2579dbe49)), closes [#172](https://github.com/ExaDev/agent-shim/issues/172)

### Code Refactoring

* **frontdoor:** name the trust variable a combined bundle is resolved for ([3b43f4a](https://github.com/ExaDev/agent-shim/commit/3b43f4ae8362522f7b1d65ee1371c8f553865ad0))

## [8.0.0](https://github.com/ExaDev/agent-shim/compare/v7.14.0...v8.0.0) (2026-10-04)

### ⚠ BREAKING CHANGES

* **headroom:** ensureHeadroom returns { socketPath } instead of { port };
  SupervisorPorts drops freePort and isPortFree, gains socketTrust, and its
  spawnHeadroom and ready take the socket path; LayoutPaths gains
  headroomSocketDir and headroomStateFile names state.v2.json. Launched
  sessions no longer receive HEADROOM_PROXY_URL, since the daemon has no
  TCP address.

### Bug Fixes

* **headroom:** pin the fork commit that adds proxy --uds ([bf36064](https://github.com/ExaDev/agent-shim/commit/bf36064b395ec9d78da47eca06c6c19dc490c659))
* **headroom:** reach the headroom daemon only over an owner-only unix socket ([eb2a25c](https://github.com/ExaDev/agent-shim/commit/eb2a25c9ff82a5e6b63f8a9cd0554ba50bc2c04f)), closes [#68](https://github.com/ExaDev/agent-shim/issues/68)

## [7.14.0](https://github.com/ExaDev/agent-shim/compare/v7.13.2...v7.14.0) (2026-10-04)

### Features

* **frontdoor:** make the door's upstream dials interception-proof ([4eadab3](https://github.com/ExaDev/agent-shim/commit/4eadab3c52e98d52dc81445aa272935de523eaae))

## [7.13.2](https://github.com/ExaDev/agent-shim/compare/v7.13.1...v7.13.2) (2026-10-03)

### Bug Fixes

* **types:** bundle library declarations into one file ([41d3ef8](https://github.com/ExaDev/agent-shim/commit/41d3ef87cfc848ffb391e3afe728d878d96bdbf0))
* **usage:** publish the UsageRecord JSON Schema ([2d07dbd](https://github.com/ExaDev/agent-shim/commit/2d07dbddc5f1df7970f19a1995e362bd1a09745d))

## [7.13.1](https://github.com/ExaDev/agent-shim/compare/v7.13.0...v7.13.1) (2026-10-03)

### Bug Fixes

* walk only the directories of ~/.claude that a rule can tell apart ([e388b74](https://github.com/ExaDev/agent-shim/commit/e388b7480079b7f76d059e5658e55d3d817873e8))

## [7.13.0](https://github.com/ExaDev/agent-shim/compare/v7.12.1...v7.13.0) (2026-10-03)

### Features

* prepare a launch from the library with prepareClaudeLaunch ([a63fff9](https://github.com/ExaDev/agent-shim/commit/a63fff93ab356bb320eda6729df56ad48f405493))

### Code Refactoring

* move the commander-free pair parsers out of the commander module ([50710b3](https://github.com/ExaDev/agent-shim/commit/50710b3d3e2a7cfb0778bc22bcc714bbeca9a113))
* split preparing a launch from spawning the child ([c78215c](https://github.com/ExaDev/agent-shim/commit/c78215c7bfff3a78c100d24c0dd5c8c280e54ecf))

### Continuous Integration

* publish the former name to GitHub Packages as well ([e277936](https://github.com/ExaDev/agent-shim/commit/e2779360b29dd5c8058055069a34c0e8e9b85e56))

## [7.12.1](https://github.com/ExaDev/agent-shim/compare/v7.12.0...v7.12.1) (2026-10-03)

### Bug Fixes

* **frontdoor:** say which request and phase a failed headroom hop belongs to ([0544c45](https://github.com/ExaDev/agent-shim/commit/0544c4572393025e550a01a2c1dade54e70c5a3d))

## [7.12.0](https://github.com/ExaDev/agent-shim/compare/v7.11.0...v7.12.0) (2026-10-03)

### Features

* print JSON from the mutating commands with --json ([628527b](https://github.com/ExaDev/agent-shim/commit/628527b19847233520229cde1eda7532069508fc))

## [7.11.0](https://github.com/ExaDev/agent-shim/compare/v7.10.2...v7.11.0) (2026-10-03)

### Features

* **frontdoor:** serve a transparent surface for redirect-arriving traffic ([cb2b3a6](https://github.com/ExaDev/agent-shim/commit/cb2b3a67f53d07595be4434d28f8ae4bb2e2b2d5))

## [7.10.2](https://github.com/ExaDev/agent-shim/compare/v7.10.1...v7.10.2) (2026-10-03)

### Documentation

* state plainly that Remote Control's websocket bypasses the proxy ([6b8c25f](https://github.com/ExaDev/agent-shim/commit/6b8c25fcc53694780e55dd529c23aa8229678a83))

## [7.10.1](https://github.com/ExaDev/agent-shim/compare/v7.10.0...v7.10.1) (2026-10-03)

### Bug Fixes

* **frontdoor:** give the headroom hop its own no-keep-alive agent ([2922ce8](https://github.com/ExaDev/agent-shim/commit/2922ce8a4cc1cb442191c192e08edbbc6a46d144))

## [7.10.0](https://github.com/ExaDev/agent-shim/compare/v7.9.0...v7.10.0) (2026-10-03)

### Features

* **frontdoor:** tee the relayed websocket into the capture and decode it offline ([9ba5ebd](https://github.com/ExaDev/agent-shim/commit/9ba5ebd03938206abd47cebc2ad5cd8d394bcddc))

## [7.9.0](https://github.com/ExaDev/agent-shim/compare/v7.8.0...v7.9.0) (2026-10-03)

### Features

* export check and doctor from the library as functions that return a report ([2b56892](https://github.com/ExaDev/agent-shim/commit/2b56892a2e7d4ffad278e300372b9c049a5bf116))

### Code Refactoring

* move the boolean environment variable parsing out of the commander module ([df60ba5](https://github.com/ExaDev/agent-shim/commit/df60ba551bbd50464c19f487c67d46197788e838))
* move the pool pick ranking report out of the pool command module ([99224a2](https://github.com/ExaDev/agent-shim/commit/99224a2fb062c458cc58691ede962897dd13782d))
* split the check report from the check command and collect it in one call ([748b4da](https://github.com/ExaDev/agent-shim/commit/748b4dac3a34b2f8335455af8a360caa33a10809))
* split the doctor report from the doctor command and collect it in one call ([430eebe](https://github.com/ExaDev/agent-shim/commit/430eebe8665748889ab1a089e17c06ffa949c45c))

## [7.8.0](https://github.com/ExaDev/agent-shim/compare/v7.7.0...v7.8.0) (2026-10-03)

### Features

* export the identity, profile, provider, pool and directory rule data layers from the library ([85c90ec](https://github.com/ExaDev/agent-shim/commit/85c90ecb609f15c18279c2325cb910e312c27a8b))

### Code Refactoring

* move the configuration profile data functions into configProfilesStore ([3d16088](https://github.com/ExaDev/agent-shim/commit/3d16088dc820a13ff922dcd2b1bf38173d706ba9))
* move the directory rule data functions into directoryRulesStore ([bb80e5e](https://github.com/ExaDev/agent-shim/commit/bb80e5e68026728ca5a33490273ac28e44a43d4c))
* move the identity data functions into identityStore ([714773d](https://github.com/ExaDev/agent-shim/commit/714773d06994eb03e85eb69d8c25ab6c9df68de7))
* move the provider data functions into providersStore ([68c34e6](https://github.com/ExaDev/agent-shim/commit/68c34e648ade2e37fd143e1174e0470885de4b76))

## [7.7.0](https://github.com/ExaDev/agent-shim/compare/v7.6.1...v7.7.0) (2026-10-03)

### Features

* **frontdoor:** admit a routed request by its tunnel's capability ([a59f72c](https://github.com/ExaDev/agent-shim/commit/a59f72cd2f6fefa9f1efa527b436bce0e2782b29))
* **frontdoor:** relay websocket upgrades on terminated sessions ([9d0f68b](https://github.com/ExaDev/agent-shim/commit/9d0f68bde2a302fad21be9a3bda16562ddbd0f0a))

## [7.6.1](https://github.com/ExaDev/agent-shim/compare/v7.6.0...v7.6.1) (2026-10-03)

### Bug Fixes

* **frontdoor:** replace a door older than the launcher instead of joining it ([2c3cba6](https://github.com/ExaDev/agent-shim/commit/2c3cba615799b379f4a3993ff6e35ce401676908))

## [7.6.0](https://github.com/ExaDev/agent-shim/compare/v7.5.0...v7.6.0) (2026-10-03)

### Features

* **frontdoor:** tap the control plane's stream at the byte level ([d06db3e](https://github.com/ExaDev/agent-shim/commit/d06db3eb56432a8c2b029f13edca09c0d811d1c7))

### Bug Fixes

* classify codex-quota.json, file-transfers and settings backups in the default map ([d9977a2](https://github.com/ExaDev/agent-shim/commit/d9977a280a77cfd3786bc16808e83e6aa6a7af4a))
* **frontdoor:** keep the tap ALPN list module-private ([3cb62ca](https://github.com/ExaDev/agent-shim/commit/3cb62ca6a4c9483f173519c5e42a2f95edb6d6bf))
* **frontdoor:** mirror the client's ALPN choice on a tap session's upstream ([8451039](https://github.com/ExaDev/agent-shim/commit/8451039c6462b415742fea636467d8e9d9837b4d))

### Documentation

* **frontdoor:** state the stream tap's compressed-frame caveat plainly ([1838a92](https://github.com/ExaDev/agent-shim/commit/1838a923d32060c528cfcb83c272ee5de9f74f3f))

## [7.5.0](https://github.com/ExaDev/agent-shim/compare/v7.4.0...v7.5.0) (2026-10-03)

### Features

* export the state root layout, configuration schemas and typed errors from the library ([4ab500e](https://github.com/ExaDev/agent-shim/commit/4ab500ed85c41506f9aacb5094847f4cdfe55f14))

## [7.4.0](https://github.com/ExaDev/agent-shim/compare/v7.3.0...v7.4.0) (2026-10-03)

### Features

* **frontdoor:** terminate platform.claude.com on the CONNECT surface ([d19c144](https://github.com/ExaDev/agent-shim/commit/d19c1449af517163cbc15ef1ae701f81245cba6b))

## [7.3.0](https://github.com/ExaDev/agent-shim/compare/v7.2.0...v7.3.0) (2026-10-03)

### Features

* **frontdoor:** decide capture from the environment in one testable place ([ce0323b](https://github.com/ExaDev/agent-shim/commit/ce0323b9797cd2fc0a44356b56a491d542517120))

### Bug Fixes

* **frontdoor:** keep the capture env constant module-private ([8688cc7](https://github.com/ExaDev/agent-shim/commit/8688cc735cd2a424faf7519f01488ffb82d016c1))

### Documentation

* name the Keychain credential hash's derivation from the farm path ([9c3ae92](https://github.com/ExaDev/agent-shim/commit/9c3ae927303683babeb18818acfaed763416ae16))

## [7.2.0](https://github.com/ExaDev/agent-shim/compare/v7.1.3...v7.2.0) (2026-10-03)

### Features

* **frontdoor:** capture the CONNECT surface's targets and piped exchanges ([fc1ae12](https://github.com/ExaDev/agent-shim/commit/fc1ae124eefd6867e96e303312f9db7b1849c45b))

### Continuous Integration

* keep the Scoop claude-use manifest tracking releases ([bdd8c59](https://github.com/ExaDev/agent-shim/commit/bdd8c592b78a6fd3a644a500a03e916afb6d7120))

## [7.1.3](https://github.com/ExaDev/agent-shim/compare/v7.1.2...v7.1.3) (2026-10-03)

### Documentation

* note that sessions launched under the former name still reach the front door ([24dcd4c](https://github.com/ExaDev/agent-shim/commit/24dcd4ce115469360e574fbdd1cb299f81b4be9c))

## [7.1.2](https://github.com/ExaDev/agent-shim/compare/v7.1.1...v7.1.2) (2026-10-03)

### Bug Fixes

* **frontdoor:** accept the former x-claude-use-* wire headers ([43cbf2d](https://github.com/ExaDev/agent-shim/commit/43cbf2d6a6b06e5ebe0ff0bb777672df9a97640c))
* keep the wire header prefixes module-private ([b77a9f5](https://github.com/ExaDev/agent-shim/commit/b77a9f5fad52804773d9db7d1cbe01e0ca93fb6f))

### Continuous Integration

* release on more commit types and list them in the changelog ([d96f218](https://github.com/ExaDev/agent-shim/commit/d96f2184b693197112fdefa3ccc759dcbeca7cd7))

## [7.1.1](https://github.com/ExaDev/agent-shim/compare/v7.1.0...v7.1.1) (2026-10-03)

### Bug Fixes

* **frontdoor:** keep the provider base URL's path when forwarding ([c88b3ce](https://github.com/ExaDev/agent-shim/commit/c88b3ce2297281424e894e5132249d2e411d8dc4))

## [7.1.0](https://github.com/ExaDev/agent-shim/compare/v7.0.0...v7.1.0) (2026-10-03)

### Features

* publish the build to npm under the former claude-use name too ([573a137](https://github.com/ExaDev/agent-shim/commit/573a137c497bd75c56d71911ee6d8a42e287e9d2))

## [7.0.0](https://github.com/ExaDev/agent-shim/compare/v6.2.3...v7.0.0) (2026-10-03)

### ⚠ BREAKING CHANGES

* a configuration that relied on all: true opening runtime must now set
  runtime: true as well.
* the npm package is now agent-shim, and release assets, the Homebrew formula and
  the Scoop manifest are named agent-shim-*.

### Features

* rename claude-use to agent-shim ([3d6df09](https://github.com/ExaDev/agent-shim/commit/3d6df091620e5272c7f517dce1d284f50cd601ac))

### Bug Fixes

* keep runtime closed under the all category shorthand ([af43da1](https://github.com/ExaDev/agent-shim/commit/af43da11787fef659268cd400af6b11a3917fe73))

## [6.2.3](https://github.com/ExaDev/claude-use/compare/v6.2.2...v6.2.3) (2026-10-03)

### Bug Fixes

* **headroom:** verify the installed commit against a pinned source ([f0535da](https://github.com/ExaDev/claude-use/commit/f0535da5280026b826229e588f4deb544fed708a))
* **headroom:** write state.json atomically ([79601fb](https://github.com/ExaDev/claude-use/commit/79601fbf26cfc09e798b99df54542522ceacef5b))

## [6.2.2](https://github.com/ExaDev/claude-use/compare/v6.2.1...v6.2.2) (2026-10-03)

### Bug Fixes

* **headroom:** pin the default install source to the streaming passthrough build ([7411860](https://github.com/ExaDev/claude-use/commit/7411860503850ec9183e7e96af2058cd671e36a8))

## [6.2.1](https://github.com/ExaDev/claude-use/compare/v6.2.0...v6.2.1) (2026-10-03)

### Bug Fixes

* **headroom:** scope sessions and state writes to the owning supervisor ([db32d8a](https://github.com/ExaDev/claude-use/commit/db32d8a69a71a9abf454fbdcf6e17d2b994c467c))

## [6.2.0](https://github.com/ExaDev/claude-use/compare/v6.1.0...v6.2.0) (2026-10-02)

### Features

* **check:** report the member a pool selection would pick ([3b07160](https://github.com/ExaDev/claude-use/commit/3b07160d144494613d1bf21b6701dbebc55be019))
* **config:** pools and the pool selector for identity choice ([070a78c](https://github.com/ExaDev/claude-use/commit/070a78cae7663cb45ddf025627302cf0b604e3b3))
* **config:** publish the pools and selector schemas ([fd89a12](https://github.com/ExaDev/claude-use/commit/fd89a12ae394a7bd7ed18fbe0dce0d5da292214e))
* **doctor:** audit pools and pool selectors in rules and the active-identity file ([e15799c](https://github.com/ExaDev/claude-use/commit/e15799c8e6ef168255b6a7058c711921f75c7d23))
* **launcher:** resolve a pool selector to one member at launch ([d441e91](https://github.com/ExaDev/claude-use/commit/d441e91168d76a2ce73088e7c913b4baef8e8c5c))
* **pool:** add the pool command noun with add, set, list, show, remove, use and pick ([6eb4d42](https://github.com/ExaDev/claude-use/commit/6eb4d42ac42198e9dd97a181dc437429fece63ed))
* **usage:** rank pool members by plan-weighted quota expiring soonest ([4adb7a7](https://github.com/ExaDev/claude-use/commit/4adb7a7fb5aad39420e214bc4bcf950f3e4a175a))
* **usage:** rank pool members from the usage store and remember the last pick per directory ([a19422c](https://github.com/ExaDev/claude-use/commit/a19422c11c368a96d10812f9890114459258a754))

## [6.1.0](https://github.com/ExaDev/claude-use/compare/v6.0.0...v6.1.0) (2026-10-02)

### Features

* **launcher:** opt-in trackUsage routes plain OAuth launches through the front door ([62f0e18](https://github.com/ExaDev/claude-use/commit/62f0e18bc5a1231f3a0fb36d171cb379fb469413))

## [6.0.0](https://github.com/ExaDev/claude-use/compare/v5.5.0...v6.0.0) (2026-10-02)

### ⚠ BREAKING CHANGES

* the npm package requires Node 22.18 or later, or 24 and above.

### Build System

* require Node 22.18 or later, and take cosmiconfig 10 ([cd739d0](https://github.com/ExaDev/claude-use/commit/cd739d0a8a1b97709d7089a2aa78be2c229fd631))

## [5.5.0](https://github.com/ExaDev/claude-use/compare/v5.4.1...v5.5.0) (2026-10-02)

### Features

* **usage:** pull OpenRouter's key, credit and free-model quota into the snapshot ([b272fdd](https://github.com/ExaDev/claude-use/commit/b272fddaad5dd40a3de8eca39913060463467ff4))
* **usage:** pull z.ai's quota from its usage endpoint into the snapshot ([c683bbe](https://github.com/ExaDev/claude-use/commit/c683bbeb2268d37efc9c979fedc27f443f88db76))

## [5.4.1](https://github.com/ExaDev/claude-use/compare/v5.4.0...v5.4.1) (2026-10-02)

### Bug Fixes

* **install:** install the latest GitHub release's exact version on macOS x64 ([e621f5a](https://github.com/ExaDev/claude-use/commit/e621f5ae1181edbdd3f7d88fc3f760b7dd6b483c))

## [5.4.0](https://github.com/ExaDev/claude-use/compare/v5.3.0...v5.4.0) (2026-10-02)

### Features

* **launcher:** warn at launch when the identity's recorded quota window is nearly used ([9172891](https://github.com/ExaDev/claude-use/commit/9172891884cdbfd2ef6252e44d452d99d2f6fd06))

## [5.3.0](https://github.com/ExaDev/claude-use/compare/v5.2.0...v5.3.0) (2026-10-02)

### Features

* **usage:** publish the usage snapshot schema and export its reader ([2761436](https://github.com/ExaDev/claude-use/commit/2761436bb0c6e73e9ed15a550be29bcd980557a7))

## [5.2.0](https://github.com/ExaDev/claude-use/compare/v5.1.1...v5.2.0) (2026-10-02)

### Features

* **frontdoor:** let response middleware follow the body and see the request ([28066cc](https://github.com/ExaDev/claude-use/commit/28066cc144c7297b686be020f52e618591d35609))
* **fs:** append to an owner-only file without ever widening its mode ([85fe839](https://github.com/ExaDev/claude-use/commit/85fe8395e17a07549a682921c79d1f983e1bb158))
* **usage:** record per-identity usage and quota in the front door ([cf83ceb](https://github.com/ExaDev/claude-use/commit/cf83ceb3a93a46f9b054307d18ee20efce649ba1)), references [#53](https://github.com/ExaDev/claude-use/issues/53)

## [5.1.1](https://github.com/ExaDev/claude-use/compare/v5.1.0...v5.1.1) (2026-10-02)

### Bug Fixes

* **build:** declare the node types the declaration build relies on ([82e7814](https://github.com/ExaDev/claude-use/commit/82e78144e53520b9fd8f7410d0ff3c9f7a1a5a0f))

## [5.1.0](https://github.com/ExaDev/claude-use/compare/v5.0.1...v5.1.0) (2026-10-01)

### Features

* **headroom:** configurable token-saving settings in the global headroom block ([2581a81](https://github.com/ExaDev/claude-use/commit/2581a812a7d3f8fa840d7a0396ef20063e6ac407)), closes [#58](https://github.com/ExaDev/claude-use/issues/58)

## [5.0.1](https://github.com/ExaDev/claude-use/compare/v5.0.0...v5.0.1) (2026-10-01)

### Bug Fixes

* **launcher:** exempt loopback from an inherited proxy for provider launches ([753c715](https://github.com/ExaDev/claude-use/commit/753c715ab0b92c6fdf1a2945c7574b0df760ed29)), closes [#64](https://github.com/ExaDev/claude-use/issues/64)

## [5.0.0](https://github.com/ExaDev/claude-use/compare/v4.5.0...v5.0.0) (2026-10-01)

### ⚠ BREAKING CHANGES

* **library:** the library no longer exports startMitmServer,
  realMitmEffects, realMitmCertStore, MITM_INTERCEPT_HOST,
  HEADROOM_SERVED_PATH_PREFIX, servedByHeadroom or the Mitm* types.
  Use startConnectServer, realConnectEffects, realConnectCertStore,
  CONNECT_INTERCEPT_HOST, ROUTED_PATH_PREFIX, servedByPipeline and the
  Connect* types. The CONNECT server now requires a launch capability
  on every request and takes ConnectServerConfig, which differs from
  MitmServerConfig.

### Features

* **frontdoor:** apply the headroom hop and pass every provider through the door ([bf083bd](https://github.com/ExaDev/claude-use/commit/bf083bdda5b6c52277b6af887b3963ba679a3cd2))
* **launcher:** route every provider and headroom session through the front door ([9b28919](https://github.com/ExaDev/claude-use/commit/9b2891959684d81757ca836ef5548d6cba0a5cb1))
* **library:** export the front door's CONNECT surface and lifecycle ([b7fdb36](https://github.com/ExaDev/claude-use/commit/b7fdb36504a357d644ca1f5ce724e31fbe0dcea8))

### Bug Fixes

* **frontdoor:** authenticate every CONNECT and bound the surface's connections ([a133609](https://github.com/ExaDev/claude-use/commit/a13360935e942d9fc2a62fa2d4a955ae5be45a06)), closes [#63](https://github.com/ExaDev/claude-use/issues/63)
* **frontdoor:** authenticate the door to the child before it sends credentials ([52c1acb](https://github.com/ExaDev/claude-use/commit/52c1acb320300ba6e8d7c993f74af13683ea1275))
* **frontdoor:** bound the listener probe against a silent squatter ([abbb5c2](https://github.com/ExaDev/claude-use/commit/abbb5c265c86ad55fecf3fd87ede947f687cb6ce))
* **frontdoor:** keep provider credentials out of the headroom hop ([9caad5a](https://github.com/ExaDev/claude-use/commit/9caad5acf74d8e77ecfbf15bee77944225f8f0b3))
* **frontdoor:** keep tokenised sessions visible to the supervisor and store capabilities owner-only ([4de7e78](https://github.com/ExaDev/claude-use/commit/4de7e78efe1bde7c62ac99b731ec25b04443a8f0))
* **frontdoor:** let a listener move off an occupied sticky port ([4198705](https://github.com/ExaDev/claude-use/commit/4198705ee58577e77bdf7238c59e65fe97f2b516))
* **frontdoor:** own headroom's per-request upstream header and serve bare /v1/ targets ([5cb4277](https://github.com/ExaDev/claude-use/commit/5cb42775f9570147c08899f89596e9ba85fb1b15))
* **frontdoor:** require a per-launch capability before routing anything ([6a86d91](https://github.com/ExaDev/claude-use/commit/6a86d91cd28fadcb8fed522b934b73ea2b4a20a1))
* **frontdoor:** strip hop-by-hop headers from forwarded responses ([8931913](https://github.com/ExaDev/claude-use/commit/8931913df24b128a735811c155f58d6a2ceaafcc))

### Performance Improvements

* **frontdoor:** cache pass-through routes so their connection pools persist ([3d85d57](https://github.com/ExaDev/claude-use/commit/3d85d5794041a653aad60272b72325cd9193921e))

## [4.5.0](https://github.com/ExaDev/claude-use/compare/v4.4.0...v4.5.0) (2026-10-01)

### Features

* publish a library export surface alongside the CLI binary ([16a87c6](https://github.com/ExaDev/claude-use/commit/16a87c6329fa5cacd3fe212c689839bc860021b5)), references [#37](https://github.com/ExaDev/claude-use/issues/37)

## [4.4.0](https://github.com/ExaDev/claude-use/compare/v4.3.0...v4.4.0) (2026-10-01)

### Features

* **credential:** cache resolved credentials with a ttl and a chosen store ([2742e2e](https://github.com/ExaDev/claude-use/commit/2742e2e76048d9599ca48c230fa18e20c5369a90)), references [#46](https://github.com/ExaDev/claude-use/issues/46)

## [4.3.0](https://github.com/ExaDev/claude-use/compare/v4.2.1...v4.3.0) (2026-10-01)

### Features

* **credential:** store a setup-token token for an identity ([5b8b403](https://github.com/ExaDev/claude-use/commit/5b8b403f1ec6c365a36f75aca2bb03508acba832)), references [#45](https://github.com/ExaDev/claude-use/issues/45)

## [4.2.1](https://github.com/ExaDev/claude-use/compare/v4.2.0...v4.2.1) (2026-10-01)

### Bug Fixes

* **headroom:** pin the default install source to a commit and warn on moving git refs ([ecc4cdc](https://github.com/ExaDev/claude-use/commit/ecc4cdc6fbe1a1383138336ceb633b436be8824a)), closes [#54](https://github.com/ExaDev/claude-use/issues/54)

## [4.2.0](https://github.com/ExaDev/claude-use/compare/v4.1.0...v4.2.0) (2026-09-30)

### Features

* **frontdoor:** add the front-door daemon with its ordered routing pipeline ([db7ca79](https://github.com/ExaDev/claude-use/commit/db7ca79d610b8f10ec442884b0e9f56020c73483))
* **frontdoor:** mount the codex translation in process and retire the codex daemon ([3489832](https://github.com/ExaDev/claude-use/commit/348983294534c840e1b30a6d92abf1bafea61c8d))

## [4.1.0](https://github.com/ExaDev/claude-use/compare/v4.0.0...v4.1.0) (2026-09-30)

### Features

* add a codex provider kind served by a supervised translation daemon ([9d07d40](https://github.com/ExaDev/claude-use/commit/9d07d402046bbe52fa5a6b55f93b3ffd5ffb1a61))

## [4.0.0](https://github.com/ExaDev/claude-use/compare/v3.0.0...v4.0.0) (2026-09-30)

### ⚠ BREAKING CHANGES

* provider files no longer accept tokenEnv, tokenCommand,
  authScheme or a credential variable in env; use a credential block instead.
  A file still in the old format is refused with its exact replacement, and the
  --token-env, --token-command and --auth-scheme options are gone.

### Features

* report credentials in check and old-format providers in doctor ([eada1de](https://github.com/ExaDev/claude-use/commit/eada1de93601210551eee58b6f4a8e4f1cd3b152))
* resolve provider and identity tokens from a shared credential block ([affe491](https://github.com/ExaDev/claude-use/commit/affe4913c3ae36a2c4d0adea7be41c961498d3eb))

## [3.0.0](https://github.com/ExaDev/claude-use/compare/v2.9.0...v3.0.0) (2026-09-30)

### ⚠ BREAKING CHANGES

* rules is now rule, and rule add no longer updates an
  existing rule (use rule set). profile create, wizard and set-default
  are profile add, set and use. identity set-default-profile is identity
  set --default-profile, and identity resolve is identity
  resolve-conflicts. configure takes --identity instead of a positional
  identity. rules add --profile is rule add --config-profile.
  profile set --skip-permissions, --remote-control and --headroom are
  --launch-skip-permissions, --launch-remote-control and
  --launch-headroom. CLAUDE_ACCOUNT is CLAUDE_USE_IDENTITY. --category,
  --entry, --share, --hide and --extends take one value per occurrence
  instead of a comma list. A launch naming a missing identity or
  configuration profile now exits 1.

### Features

* one command grammar, flag spelling and error path for claude-use ([ecbc90a](https://github.com/ExaDev/claude-use/commit/ecbc90a94d41cc9c3813bf80a6f1aeb794ba9cf4))

## [2.9.0](https://github.com/ExaDev/claude-use/compare/v2.8.0...v2.9.0) (2026-09-30)

### Features

* **providers:** token commands and API key auth scheme ([ce730bb](https://github.com/ExaDev/claude-use/commit/ce730bb8343c804a50cb571d799eca51e915bfb7))

### Bug Fixes

* default the supervised headroom proxy to HTTP/1.1 upstream ([ad9f837](https://github.com/ExaDev/claude-use/commit/ad9f8379cf6d13b9740e02664207f3d80d1cde17))

## [2.8.0](https://github.com/ExaDev/claude-use/compare/v2.7.0...v2.8.0) (2026-09-27)

### Features

* add --headroom/--no-headroom one-off launch flags ([94e1a2c](https://github.com/ExaDev/claude-use/commit/94e1a2cf29daec32df1aaefcfb9b40ccd96b0f6c))

## [2.7.0](https://github.com/ExaDev/claude-use/compare/v2.6.0...v2.7.0) (2026-09-27)

### Features

* route OAuth sessions through a TLS-terminating MITM proxy for headroom ([48ce107](https://github.com/ExaDev/claude-use/commit/48ce1070837fc7a6f9c087635a2e874c1e10e8a0))

## [2.6.0](https://github.com/ExaDev/claude-use/compare/v2.5.4...v2.6.0) (2026-09-27)

### Features

* allow a provider to carry a fixed credential instead of tokenEnv ([5598e3c](https://github.com/ExaDev/claude-use/commit/5598e3ca7098605bc773ec96e622a2ebfed0f8e3))

## [2.5.4](https://github.com/ExaDev/claude-use/compare/v2.5.3...v2.5.4) (2026-09-27)

### Bug Fixes

* keep the headroom daemon's port stable across restarts ([bb7da4f](https://github.com/ExaDev/claude-use/commit/bb7da4f385478920eefd9f5b6013a55332e38621))

## [2.5.3](https://github.com/ExaDev/claude-use/compare/v2.5.2...v2.5.3) (2026-09-27)

### Bug Fixes

* reap the headroom proxy and read zombie pids as dead ([e31eb21](https://github.com/ExaDev/claude-use/commit/e31eb217c1afa47c8828e6abc60575761aa5530b))
* treat a zombie identity-lock holder as dead ([72ff6f2](https://github.com/ExaDev/claude-use/commit/72ff6f2e2caf7e068c175a55be79ad9fc96c2467))

## [2.5.2](https://github.com/ExaDev/claude-use/compare/v2.5.1...v2.5.2) (2026-09-27)

### Bug Fixes

* name the headroom distribution correctly in the default install spec ([a6167cd](https://github.com/ExaDev/claude-use/commit/a6167cd63809251877f06a1ad827d7a4f3675fa2))
* pin the headroom source to the per-session-savings branch ([10be19c](https://github.com/ExaDev/claude-use/commit/10be19c1a164ad52cefee0b05250b7bf1bab5ca6))

## [2.5.1](https://github.com/ExaDev/claude-use/compare/v2.5.0...v2.5.1) (2026-09-27)

### Bug Fixes

* resolve launch flags from the cascade on escape-hatch launches ([98e7e48](https://github.com/ExaDev/claude-use/commit/98e7e48020fe5872c5c6eba23f4d76372ea1a6bf))

## [2.5.0](https://github.com/ExaDev/claude-use/compare/v2.4.2...v2.5.0) (2026-09-27)

### Features

* route launches through a supervised headroom daemon ([47912fd](https://github.com/ExaDev/claude-use/commit/47912fd1783984435e33ac0ba3220d4af805dcf7))
* route launches through named API providers ([9d41cb6](https://github.com/ExaDev/claude-use/commit/9d41cb606add2eeb835f3d50194209c6f1354338))

## [2.4.2](https://github.com/ExaDev/claude-use/compare/v2.4.1...v2.4.2) (2026-09-17)

### Bug Fixes

* preserve literal -- when forwarding args in claude-use run ([f046c44](https://github.com/ExaDev/claude-use/commit/f046c44cea02bf7137395f81ac92390f814dded8))

## [2.4.1](https://github.com/ExaDev/claude-use/compare/v2.4.0...v2.4.1) (2026-09-14)

### Bug Fixes

* **lint:** resolve @exadev/eslint-config fallout in cli/claudeShim ([8307bf1](https://github.com/ExaDev/claude-use/commit/8307bf1a490d656a924a63f1c21e4cfcf250aaa7))
* **lint:** resolve @exadev/eslint-config fallout in configure/rules ([a4baf9d](https://github.com/ExaDev/claude-use/commit/a4baf9d02178b8235eab1758790305028210a432))
* **lint:** resolve @exadev/eslint-config fallout in doctor/identity ([8beeff5](https://github.com/ExaDev/claude-use/commit/8beeff52ac758d2feb69451765245fcdf95cf88e))
* **lint:** resolve @exadev/eslint-config fallout in remaining src/* ([81dbd90](https://github.com/ExaDev/claude-use/commit/81dbd9077ed7592094e0d0be931df4f32158f927))
* **lint:** resolve @exadev/eslint-config fallout in scripts/release config ([ff353d8](https://github.com/ExaDev/claude-use/commit/ff353d8ecb41fe5fd40567253b8be9a25871f8c6))
* **lint:** resolve @exadev/eslint-config fallout in src/config ([17a0c36](https://github.com/ExaDev/claude-use/commit/17a0c360e3ea70fa5c7434d3b65a113390e68273))
* **lint:** resolve @exadev/eslint-config fallout in src/launcher ([81fe0a8](https://github.com/ExaDev/claude-use/commit/81fe0a84589e2cd1be051461039944a8710eb709))
* **lint:** resolve @exadev/eslint-config fallout in src/resolve ([98a7e67](https://github.com/ExaDev/claude-use/commit/98a7e6777e812136b5408ce73294a453c6f80f8a))
* repair NUL-byte corruption in dedupeDiagnostics's key template ([341185d](https://github.com/ExaDev/claude-use/commit/341185d5547fb2b9b7a9a549c0f8078a08c7177a))

## [2.4.0](https://github.com/ExaDev/claude-use/compare/v2.3.1...v2.4.0) (2026-09-12)

### Features

* default the new-identity wizard's profile prompt to skip ([eb2faf8](https://github.com/ExaDev/claude-use/commit/eb2faf80c2b8a8b5532f96c6d1d228086c31a0f3))

## [2.3.1](https://github.com/ExaDev/claude-use/compare/v2.3.0...v2.3.1) (2026-09-12)

### Bug Fixes

* retry the npm tarball fetch long enough to survive real propagation lag ([579b7b2](https://github.com/ExaDev/claude-use/commit/579b7b24c158d5b59f95b5e87f194a4c6f1fe58f))

## [2.3.0](https://github.com/ExaDev/claude-use/compare/v2.2.0...v2.3.0) (2026-09-12)

### Features

* auto-resolve a runtime-category farm collision instead of asking ([3b7d3ee](https://github.com/ExaDev/claude-use/commit/3b7d3ee4fc1a282ffb21c36d934067ac35746701))

## [2.2.0](https://github.com/ExaDev/claude-use/compare/v2.1.0...v2.2.0) (2026-09-12)

### Features

* report which claude-use a bare command name actually resolves to ([75ae588](https://github.com/ExaDev/claude-use/commit/75ae58806d710212a485d42b133eb94eb1bcc050))

### Bug Fixes

* keep listing identities when one identity.json cannot be read ([d863334](https://github.com/ExaDev/claude-use/commit/d863334d73afdd8c93a2776c4076dd9e8e6959bc))

## [2.1.0](https://github.com/ExaDev/claude-use/compare/v2.0.4...v2.1.0) (2026-09-11)

### Features

* allow @ in the body of identity and profile names ([838b99c](https://github.com/ExaDev/claude-use/commit/838b99c79fd5614fcd8149cd9c23f39e453c64d4))

## [2.0.4](https://github.com/ExaDev/claude-use/compare/v2.0.3...v2.0.4) (2026-09-11)

### Bug Fixes

* reject an invalid identity name before offering the creation wizard ([91442d0](https://github.com/ExaDev/claude-use/commit/91442d04b02f2dfe00eb2a39e5244ef29659ff95))

## [2.0.3](https://github.com/ExaDev/claude-use/compare/v2.0.2...v2.0.3) (2026-09-11)

### Bug Fixes

* refresh dependencies to clear the five high and two moderate audit advisories ([219e0a3](https://github.com/ExaDev/claude-use/commit/219e0a3d4fdb5ddb3fa58fa7c0d1c9de8da2b792))

## [2.0.2](https://github.com/ExaDev/claude-use/compare/v2.0.1...v2.0.2) (2026-08-21)

### Bug Fixes

* convert createProfile's raw ZodError throw into ConfigValidationError ([423eddf](https://github.com/ExaDev/claude-use/commit/423eddfa17d41b0f94c0283fc2ddf713882ea302))
* convert directoryRules' raw parse/Error throws into CliError subclasses ([74cfe16](https://github.com/ExaDev/claude-use/commit/74cfe160d861eab7fa2293eff990b3db5384e24f))

## [2.0.1](https://github.com/ExaDev/claude-use/compare/v2.0.0...v2.0.1) (2026-08-21)

### Bug Fixes

* convert addIdentity's Zod validation failure into a CliError ([d03712a](https://github.com/ExaDev/claude-use/commit/d03712a04cf5f4ed3486f81c8ab6e765cf3a0b5b))

## [2.0.0](https://github.com/ExaDev/claude-use/compare/v1.5.0...v2.0.0) (2026-08-19)

### ⚠ BREAKING CHANGES

* history (projects, sessions, session-env, teams, tasks,
  todos, history.jsonl, transcripts, paste-cache, file-history, plans,
  workflows, jobs, debug, downloads, chrome) is now shared between identities
  by default. Anyone relying on the old closed-by-default behaviour for
  confidentiality between identities must now set categories.history=false
  explicitly, via a configuration profile, directory rule, or
  ~/.claude-use/config.json's global categories override.

### Features

* share history by default, isolating identities on credentials alone ([bc8a9bd](https://github.com/ExaDev/claude-use/commit/bc8a9bdab232fb4c68612f380360dc4e850a6ec9))

### Bug Fixes

* override nanoid to ^3.3.18 to clear GHSA-2v37-7h3g-55p8 ([114a8dc](https://github.com/ExaDev/claude-use/commit/114a8dc0a7df52eb07ae0b001f5627761916d1e0))

## [1.5.0](https://github.com/ExaDev/claude-use/compare/v1.4.0...v1.5.0) (2026-08-07)

### Features

* offer an identity setup wizard when [@name](https://github.com/name) targets a missing identity ([62c5819](https://github.com/ExaDev/claude-use/commit/62c5819cafaa24bbe5f1cdc711b336225413a0ab))

### Bug Fixes

* override js-yaml to ^4.3.1 to clear CVE-2026-59870 ([57eede9](https://github.com/ExaDev/claude-use/commit/57eede98d06f30e74bcd3051a77105bd276455e1))

## [1.4.0](https://github.com/ExaDev/claude-use/compare/v1.3.2...v1.4.0) (2026-08-06)

### Features

* add a unified profile wizard and offer it when a profile is missing ([218f531](https://github.com/ExaDev/claude-use/commit/218f53154334fa9921638f7b0a966b09906bedf5))

## [1.3.2](https://github.com/ExaDev/claude-use/compare/v1.3.1...v1.3.2) (2026-08-06)

### Bug Fixes

* catch known errors at the top level instead of crashing with a stack trace ([e7523a6](https://github.com/ExaDev/claude-use/commit/e7523a6d019258aab4feee93ccf7f36c47492c89))

## [1.3.1](https://github.com/ExaDev/claude-use/compare/v1.3.0...v1.3.1) (2026-08-05)

### Bug Fixes

* run the PR-triggered platform build jobs even though semantic-release is skipped ([a2058d5](https://github.com/ExaDev/claude-use/commit/a2058d5ae1569654719f20d1470d00e304e78eaf)), references [#7](https://github.com/ExaDev/claude-use/issues/7)

## [1.3.0](https://github.com/ExaDev/claude-use/compare/v1.2.1...v1.3.0) (2026-08-05)

### Features

* build and smoke test each platform binary on pull requests ([7c297b3](https://github.com/ExaDev/claude-use/commit/7c297b3de25c0cef073b8c41af495f39f91241fb))

## [1.2.1](https://github.com/ExaDev/claude-use/compare/v1.2.0...v1.2.1) (2026-08-05)

### Bug Fixes

* scope the shared Turbo cache key by runner architecture, not just OS ([7e43b7f](https://github.com/ExaDev/claude-use/commit/7e43b7f7e80e06a80f82ad452c1639ec249608ce))

## [1.2.0](https://github.com/ExaDev/claude-use/compare/v1.1.0...v1.2.0) (2026-08-05)

### Features

* build the bundle in prepare so a git-based install actually works ([f9166d5](https://github.com/ExaDev/claude-use/commit/f9166d5b148a8a4c978811557b5ec38e5add82af))

## [1.1.0](https://github.com/ExaDev/claude-use/compare/v1.0.0...v1.1.0) (2026-08-05)

### Features

* publish claude-use as @exadev/claude-use to GitHub Packages ([aa9d5bc](https://github.com/ExaDev/claude-use/commit/aa9d5bcb32451df86a039d46f9f431f9f2bf5794))

## [1.0.0](https://github.com/ExaDev/claude-use/compare/v0.6.0...v1.0.0) (2026-08-05)

### ⚠ BREAKING CHANGES

* none -- this commit changes no behavior. It marks the
  existing CLI and configuration surface as the v1.0 stable public API,
  triggering the major version bump to reflect that commitment.

### Miscellaneous Chores

* declare the public API stable at v1.0.0 ([1213ae2](https://github.com/ExaDev/claude-use/commit/1213ae2c26a8e5b0e5a73aa8c5a490542d4de1a8))

## [0.6.0](https://github.com/ExaDev/claude-use/compare/v0.5.0...v0.6.0) (2026-08-05)

### Features

* add claude-use identity resolve for interactive farm-conflict resolution ([7fb1095](https://github.com/ExaDev/claude-use/commit/7fb10955a7e340a97be5873b2ff8e7b020ea680d))

## [0.5.0](https://github.com/ExaDev/claude-use/compare/v0.4.0...v0.5.0) (2026-08-04)

### Features

* add a claude-use @<name> shortcut for identity use <name> ([28868bd](https://github.com/ExaDev/claude-use/commit/28868bd88821d381a8958d5db77368887ecfad2a))

## [0.4.0](https://github.com/ExaDev/claude-use/compare/v0.3.6...v0.4.0) (2026-08-04)

### Features

* add an 'all' shorthand for every overridable category ([4ad3a96](https://github.com/ExaDev/claude-use/commit/4ad3a96a23a0bfb5e549448d4bfb1f1607aec191))

## [0.3.6](https://github.com/ExaDev/claude-use/compare/v0.3.3...v0.3.6) (2026-08-03)

v0.3.4 and v0.3.5 were tagged but never fully published — a CI concurrency race cancelled their release pipelines mid-flight (fixed below), and both tags/releases have been removed. v0.3.6 is the first version to actually ship the fixes below.

### Bug Fixes

* make the Turbo cache key unique per CI run ([660fd3d](https://github.com/ExaDev/claude-use/commit/660fd3d46bbe25bf28722520cb53fa2db7dc299e))
* don't cancel an in-flight release when a push supersedes it ([5ee1f30](https://github.com/ExaDev/claude-use/commit/5ee1f30acd56c4830ca14110c5e414bdb7c42898))
* stop trying to override the reserved GITHUB_REF_NAME variable ([e14e733](https://github.com/ExaDev/claude-use/commit/e14e73302861f684ec82195f29baf523a6bc6f57))

## [0.3.3](https://github.com/ExaDev/claude-use/compare/v0.3.2...v0.3.3) (2026-08-03)

### Bug Fixes

* override conventional-changelog-writer to fix empty changelog notes ([47e787b](https://github.com/ExaDev/claude-use/commit/47e787bdb161bfb865d524519fc8d3bc138e6940))

## [0.3.2](https://github.com/ExaDev/claude-use/compare/v0.3.1...v0.3.2) (2026-08-03)

### Bug Fixes

* re-dispatch CI against the new tag instead of relying on its push event ([b19a5ba](https://github.com/ExaDev/claude-use/commit/b19a5bac5a35c83e6fb9e36a33cfe703e90a2e98))

## [0.3.1](https://github.com/ExaDev/claude-use/compare/v0.3.0...v0.3.1) (2026-08-02)

### Bug Fixes

* point semantic-release at the SSH remote so it uses the deploy key ([ec9ff49](https://github.com/ExaDev/claude-use/commit/ec9ff49cceef95888cf2ee0de8f3453aeb72c666))
* use a deploy key so semantic-release's tag push triggers the release pipeline ([c11cda3](https://github.com/ExaDev/claude-use/commit/c11cda35cc1dbd621de8796fec18bfd952620140))

## [0.3.0](https://github.com/ExaDev/claude-use/compare/v0.2.10...v0.3.0) (2026-08-02)

### Features

* automate version decisions and changelog via semantic-release ([bb1b8a3](https://github.com/ExaDev/claude-use/commit/bb1b8a3bec0f99ff2300e843618002c95000fbea))

## [0.2.10](https://github.com/ExaDev/claude-use/compare/v0.2.9...v0.2.10) (2026-08-02)

### Bug Fixes

* install macOS x64 via npm in install.sh too, matching Homebrew ([0eb58aa](https://github.com/ExaDev/claude-use/commit/0eb58aa084f0c0feb3d4d0f849bd78b778fb573b)), references [nodejs/node#62893](https://github.com/nodejs/node/issues/62893) [#59553](https://github.com/ExaDev/claude-use/issues/59553)

## [0.2.9](https://github.com/ExaDev/claude-use/compare/v0.2.8...v0.2.9) (2026-08-02)

### Bug Fixes

* install macOS x64 Homebrew via npm instead of the broken SEA binary ([6f2f406](https://github.com/ExaDev/claude-use/commit/6f2f4068dbc9743df8d0c5528c6eabe1d416fe51)), references [nodejs/node#62893](https://github.com/nodejs/node/issues/62893) [nodejs/node#59553](https://github.com/nodejs/node/issues/59553)

## [0.2.8](https://github.com/ExaDev/claude-use/compare/v0.2.7...v0.2.8) (2026-08-02)

## [0.2.7](https://github.com/ExaDev/claude-use/compare/v0.2.6...v0.2.7) (2026-08-02)

## [0.2.6](https://github.com/ExaDev/claude-use/compare/v0.2.5...v0.2.6) (2026-08-02)

### Bug Fixes

* recognise claude.exe when dispatching launcher vs CLI mode ([7766b26](https://github.com/ExaDev/claude-use/commit/7766b260cbaad4333a17ccf0e1e2a2c92f10ab6c))

## [0.2.5](https://github.com/ExaDev/claude-use/compare/v0.2.4...v0.2.5) (2026-08-02)

## [0.2.4](https://github.com/ExaDev/claude-use/compare/v0.2.3...v0.2.4) (2026-08-02)

### Bug Fixes

* hardlink the real running binary, not a PATH-visible proxy ([1a743bc](https://github.com/ExaDev/claude-use/commit/1a743bc7a251755ce1bf0549096ebeed3beb16f6))

## [0.2.3](https://github.com/ExaDev/claude-use/compare/v0.2.2...v0.2.3) (2026-08-02)

### Bug Fixes

* use PATHEXT extension matching, not mode bits, on Windows ([5bb9ccd](https://github.com/ExaDev/claude-use/commit/5bb9ccdcfe60bc55e54ff2b15377eea1e889061e))

## [0.2.2](https://github.com/ExaDev/claude-use/compare/v0.2.1...v0.2.2) (2026-08-02)

### Bug Fixes

* redirect shim placement when invoked through a re-exec wrapper ([daffb25](https://github.com/ExaDev/claude-use/commit/daffb259c1d8a27c5a2842047523c7e213d6f141))

## [0.2.1](https://github.com/ExaDev/claude-use/compare/v0.2.0...v0.2.1) (2026-08-01)

### Bug Fixes

* resolve own executable path via PATH search, not raw argv[1] ([7bd14c6](https://github.com/ExaDev/claude-use/commit/7bd14c62e44e31c8eee48f693fd762904d672283))

## [0.2.0](https://github.com/ExaDev/claude-use/compare/v0.1.1...v0.2.0) (2026-08-01)

### Features

* add claude-use doctor, a whole-tree config-graph audit ([e770287](https://github.com/ExaDev/claude-use/commit/e770287fa94d31977330d69ac096daa3d8e33013))
* add claude-use shim enable/disable ([b97d65d](https://github.com/ExaDev/claude-use/commit/b97d65d8efefe7b5903ae478caf51c80f921666f))
* **cli:** add claude-use run to reach the launcher without a claude binary ([3759744](https://github.com/ExaDev/claude-use/commit/3759744edeb69efd281f17c2621945c96033b06e))
* **paths:** add claude-shim.json to LayoutPaths ([bc92e8b](https://github.com/ExaDev/claude-use/commit/bc92e8bdb6cc93c5d1668c2b223187f27024b97a))
* wire claude-use shim into cli.ts and doctor.ts ([6c8c023](https://github.com/ExaDev/claude-use/commit/6c8c0239c6df2f6c776e2e23a7273dd31c372229))

### Bug Fixes

* **build:** replace error cast with a type guard, preserve the cause ([2c68c9e](https://github.com/ExaDev/claude-use/commit/2c68c9e0e00353a640adf6769bf69621f449a081))
* **claudeShim:** place the shim next to the executable as invoked ([4752261](https://github.com/ExaDev/claude-use/commit/4752261f423dbf9c01378d719aeda981a2b174ba))
* **config:** replace type assertions with guards and narrower types ([2511000](https://github.com/ExaDev/claude-use/commit/2511000cc126ef382d3735bcac8e758a19f4c293))
* **configure:** verify clack results instead of casting them back to Value ([f95e109](https://github.com/ExaDev/claude-use/commit/f95e10992bef14a1e38e2630cd7d92e657773003))
* drop claude from the npm package's bin field ([ab1e9a7](https://github.com/ExaDev/claude-use/commit/ab1e9a7167a4c6e0e5a63a57ce9a3c071123153b))
* **launcher:** remove redundant casts and empty fake lock sleeps ([1c3cb42](https://github.com/ExaDev/claude-use/commit/1c3cb42e96c4e7256a5d065a0de19c6f0879f27b))
* remove redundant casts in realPorts and directoryRules ([5010709](https://github.com/ExaDev/claude-use/commit/5010709cbb0b82945e5537a32adbd8010a91446e))
* **resolve:** drop unused imports, a stale cast, and a dead assignment ([6405a07](https://github.com/ExaDev/claude-use/commit/6405a07d22336a40615b6d1fdca0411d1a0d569b))

## [0.1.1](https://github.com/ExaDev/claude-use/compare/v0.1.0...v0.1.1) (2026-08-01)

### Bug Fixes

* use the explicit npx command form to work around an npm bin-resolution bug ([4ce7f0e](https://github.com/ExaDev/claude-use/commit/4ce7f0ec1d99697cdbbfffd391d23b3d61cc1c00))

## 0.1.0 (2026-08-01)

### Features

* add a placeholder CLI entrypoint for SEA packaging proof-of-concept ([be3407e](https://github.com/ExaDev/claude-use/commit/be3407eefe09e5ce7afe5c988e8337559159e1d9))
* add CLAUDE_USE_HOME-aware path resolution ([06c0806](https://github.com/ExaDev/claude-use/commit/06c0806dcdb2306c3646bb9436c159b5faf0e371))
* add claude-use check dry-run cascade inspector ([90ced3f](https://github.com/ExaDev/claude-use/commit/90ced3fc133c334966a280624f2e2297347eeae8))
* add claude-use identity subcommands ([0d1a871](https://github.com/ExaDev/claude-use/commit/0d1a871e3f744b28e85cb295b3dd5e3a2e25caac))
* add claude-use profile subcommands ([70385fb](https://github.com/ExaDev/claude-use/commit/70385fbc8935cdd5c36fed302627a0e577d8d7ed))
* add claude-use rules subcommands ([442083d](https://github.com/ExaDev/claude-use/commit/442083de7be4c1fc0e5afa5ee4ec375cf3544050))
* add injectable launcher ports for filesystem, spawn, process, and logging ([859c401](https://github.com/ExaDev/claude-use/commit/859c401deebd39faa7573472a88f50d0648cb1ef))
* add version discovery with PATH fallback ([a7ce649](https://github.com/ExaDev/claude-use/commit/a7ce64986a14ae6af55969a99389a4cceef367d8))
* build a Node SEA binary with the stable --build-sea command ([e7db11a](https://github.com/ExaDev/claude-use/commit/e7db11a53be1a3e455925823e4807a49588c8d0d))
* build a one-off cascade override from CLI flags and env vars ([815005e](https://github.com/ExaDev/claude-use/commit/815005e80d2eb31a93f7af5688129365f6dbe202))
* build, reconcile, and atomically swap an identity's symlink farm ([7642f36](https://github.com/ExaDev/claude-use/commit/7642f36faf3ca426ec95db0dcbaecbbc26d6d390))
* classify ~/.claude entries against the shipped category map ([fecac4a](https://github.com/ExaDev/claude-use/commit/fecac4a3bdc02da882d446c6eaabad5efba75975))
* **cli:** add comma-separated key=value pair parsers ([7da1cab](https://github.com/ExaDev/claude-use/commit/7da1cab2afbc4a7a2029ec837762e12f0711e0f7))
* **config:** add atomic JSON store with read/write/patch helpers ([c2e67f8](https://github.com/ExaDev/claude-use/commit/c2e67f8ea37dc64f0dbb9cae68ecd5de853dc631))
* **configure:** add interactive claude-use configure command ([bd0d486](https://github.com/ExaDev/claude-use/commit/bd0d486cf65672b02a88c30644fb5120b03cd68b))
* decide which identity and config profile a launch resolves to ([4bce045](https://github.com/ExaDev/claude-use/commit/4bce045f0961bfa6cc470a1569279c6b7283505a))
* define Zod schemas for every claude-use configuration file ([e3aca0e](https://github.com/ExaDev/claude-use/commit/e3aca0e1e4072e79234e10629c43c4632bd0d4b3))
* detect and refuse ambient credentials that would bypass identity isolation ([bf9da22](https://github.com/ExaDev/claude-use/commit/bf9da226bf6c202451dec7d66c127e8ac60f7042))
* dispatch cli.ts to the launcher or the claude-use Commander tree ([af9377d](https://github.com/ExaDev/claude-use/commit/af9377da9271b2634b53682f9445dd86bfb4f458))
* encode real paths into ~/.claude/projects/ directory names ([d91de21](https://github.com/ExaDev/claude-use/commit/d91de212bec790e079180d7c6401dd9e021dee4c))
* expose claude-use --version via Commander ([171a46e](https://github.com/ExaDev/claude-use/commit/171a46e8acc2008886633313b48fba8ac6278254))
* expose the resolver through one facade and cover the cascade ([4c4cbda](https://github.com/ExaDev/claude-use/commit/4c4cbdaf1bd86cb2dd9a16ecd5b7fbda157d5da4))
* generate and publish JSON Schemas from Zod config schemas ([12edf2e](https://github.com/ExaDev/claude-use/commit/12edf2e5047012209d154b7bd8bfdf55f1ed01a6))
* install the built SEA binary as both claude and claude-use ([e582fa2](https://github.com/ExaDev/claude-use/commit/e582fa260f216cc41b8a0654f43d70ab832a4240))
* linearise extends graphs and assemble the directory cascade ([bcb4515](https://github.com/ExaDev/claude-use/commit/bcb45153ca86c77ebf990849f0de74247b12b1dd))
* load config files by exact path with explicit entries key ordering ([a4acf2d](https://github.com/ExaDev/claude-use/commit/a4acf2d29bbc66507b71c0f45cd1c58cd90baa5b))
* load every config file one launch's cascade is assembled from ([abd493a](https://github.com/ExaDev/claude-use/commit/abd493af80deb9cf0f998848cba0018a717742e5))
* make the esbuild bundle publishable as an npm bin package ([50771b0](https://github.com/ExaDev/claude-use/commit/50771b0398a547ae8d4f1ae46027a2441650b93b))
* orchestrate one claude launch through guard, identity, and flag resolution ([4bcdeca](https://github.com/ExaDev/claude-use/commit/4bcdeca9a3460cc836bba478c09a4de6e87c9374))
* parse --config-profile/--category/--share/--hide from launcher argv ([8577f79](https://github.com/ExaDev/claude-use/commit/8577f79738cbbeced0ec06f2f65df3739222df32))
* parse a leading [@name](https://github.com/name) identity token from launcher argv ([cffb339](https://github.com/ExaDev/claude-use/commit/cffb339b57a271398e3d1608c95482ac63e919ed))
* plan the symlink farm and reconcile data written into it ([fe65734](https://github.com/ExaDev/claude-use/commit/fe6573496341acdd48aca9d414f5a5df0a9cc42b))
* rank entries rules by a total specificity order, layer first ([662ca70](https://github.com/ExaDev/claude-use/commit/662ca702817447567b3ab281ad08dd536d89aa27))
* refuse to launch when an ambient credential would bypass identity isolation ([9151762](https://github.com/ExaDev/claude-use/commit/9151762c884a30cde2e368e60dce1b382b9997cf))
* resolve a cascade to per-entry sharing decisions in two phases ([fd5b085](https://github.com/ExaDev/claude-use/commit/fd5b08586aa315fac2fb406bc34d6c39c876c400))
* resolve launch flags and assemble the spawned binary's argv and env ([6194296](https://github.com/ExaDev/claude-use/commit/6194296237b3e8acd2f4aeb587923b5795d69a47))
* resync the active identity's farm on every claude launch ([335af65](https://github.com/ExaDev/claude-use/commit/335af650e353a4c28a79dd1b53b7577d6e06cabf))
* serialise concurrent farm resyncs of one identity behind a lock file ([d6b7862](https://github.com/ExaDev/claude-use/commit/d6b786241546ce8892e9b66d8f9d5980c79bf835))
* spawn the real claude binary and propagate its exit code ([7144517](https://github.com/ExaDev/claude-use/commit/71445176e51a4656dece81a77f6381a14a5c2301))
* split CLAUDE_EXTRA_FLAGS into multiple forwarded argv entries ([a0f4e29](https://github.com/ExaDev/claude-use/commit/a0f4e293b21c0affd90f380d65471d626adce16d))
* thread one-off --category/--share/--hide overrides into the farm resync ([4690615](https://github.com/ExaDev/claude-use/commit/4690615c9541a69fcee2997b347215cd8ca9fe87))

### Bug Fixes

* make install.sh actually download the release binary it installs ([c176320](https://github.com/ExaDev/claude-use/commit/c176320fd2fbf2e0a70e5aaf47c0ad15015526b1))
