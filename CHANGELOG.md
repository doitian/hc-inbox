# Changelog

All notable changes to this project are documented in this file.

## [0.10.0](https://github.com/doitian/hc-inbox/releases/tag/v0.10.0) - 2026-12-28

### Changed

- Rework hc-inbox-server loops to eliminate idle wakeups (#34) ([754c12c](https://github.com/doitian/hc-inbox/commit/754c12cd5523906d945fa9b67f070cb5a40a2e7b))
- Rework streaming framing and JSON/text parsing to avoid quadratic and redundant work (#35) ([d8240b8](https://github.com/doitian/hc-inbox/commit/d8240b8a48d82e758628fec10bcafd9fef062500))
- Rework Linear resource bounds/caching and reuse HTTP/1.1 client connections (#37) ([b52b0ca](https://github.com/doitian/hc-inbox/commit/b52b0cafb58a9d3481db4f480d9ba25c107ff648))

### ⚠️ Breaking Changes

- Rework redb store to schema v3 for O(limit) lists, low write amplification, and fast purges (#36) ([420e955](https://github.com/doitian/hc-inbox/commit/420e95566e0ce21c072b2b675faa9cd6f688bf26))

## [0.9.1](https://github.com/doitian/hc-inbox/releases/tag/v0.9.1) - 2026-12-27

### Fixed

- Fix outdated forwarding rule in the starter bot instructions ([dfa87ba](https://github.com/doitian/hc-inbox/commit/dfa87bacb6103a5b56a49679785003b2bbfbd6f3))

## [0.9.0](https://github.com/doitian/hc-inbox/releases/tag/v0.9.0) - 2026-12-27

### Added

- Add a and shift+a to cycle TUI tabs ([6901a5a](https://github.com/doitian/hc-inbox/commit/6901a5af258a1593e5cbfd0e7adc81d8eb81b870))

### Changed

- Rework CLI skill around what agents do with the inbox ([b931c5c](https://github.com/doitian/hc-inbox/commit/b931c5c5702c29f67a81334f95c1c7b5f543ca07))

## [0.8.0](https://github.com/doitian/hc-inbox/releases/tag/v0.8.0) - 2026-12-26

### Changed

- Rework hc-inbox-tui list into Pending, Tracking and All tabs ([50aca85](https://github.com/doitian/hc-inbox/commit/50aca85bcb69f4e522ab85a835ae8ede7b9ea0c8))

### Fixed

- Fix outdated Linear, review and truncation details in CLI skill ([42d462e](https://github.com/doitian/hc-inbox/commit/42d462e8122c04a62c4f140f30f613816a6a5e31))

### ⚠️ Breaking Changes

- Rework event streams, count long-polling and TUI live updates ([6a90993](https://github.com/doitian/hc-inbox/commit/6a909931a2d4a63459e46307e04e149f80b85693))

## [0.7.0](https://github.com/doitian/hc-inbox/releases/tag/v0.7.0) - 2026-12-25

### Added

- Support built-in sessions for pi, omp and agy ([4696f3e](https://github.com/doitian/hc-inbox/commit/4696f3ecc29b8942e1d25e8fda419a1fbc9e3c03))
- Support multi-select questions in interactive triage ([8698608](https://github.com/doitian/hc-inbox/commit/8698608e063b6569e0b3eefeecc59b14ddbe8c96))

## [0.6.1](https://github.com/doitian/hc-inbox/releases/tag/v0.6.1) - 2026-12-23

### Fixed

- Fix unused Linear test values on Windows ([97e38c8](https://github.com/doitian/hc-inbox/commit/97e38c88afca99417b5c6e71184e0658033ec176))

## [0.6.0](https://github.com/doitian/hc-inbox/releases/tag/v0.6.0) - 2026-12-23

### Added

- Add numbered question choices and keyboard shortcuts ([114bcb1](https://github.com/doitian/hc-inbox/commit/114bcb10beea25c0453596b7b47ea61436da660c))
- Add Linear project picker and sender tracking notices ([a18cd78](https://github.com/doitian/hc-inbox/commit/a18cd78874f6a93d2c0d41ca6bd4cf49938412d5))

### Changed

- Make notify_on_linear also deliver tracking notices to subscribers ([2ccd197](https://github.com/doitian/hc-inbox/commit/2ccd197fe5bb84c904b334b9436643f66ca2b39d))

### Fixed

- Fix copy question text without opening the answer dialog ([f388ef9](https://github.com/doitian/hc-inbox/commit/f388ef990313d2ac717f6a5bb504437b024d4f31))
- Fix keep reviews running when the inbox terminal closes ([1952ea7](https://github.com/doitian/hc-inbox/commit/1952ea741d637227cd9fcfedcc35b1fd7ca79991))
- Fix Linear GraphQL query complexity and rename Linear secret names ([02020d5](https://github.com/doitian/hc-inbox/commit/02020d5a84f17661f5b66f4ab6afa3d1285a1170))

### ⚠️ Breaking Changes

- Rework forwarding to preserve message status ([f7b3835](https://github.com/doitian/hc-inbox/commit/f7b383534fd5ea1c9fb3aef8d3280afc5e25f3e3))
- Add optional Linear integration and TUI batch selection ([b00b4d2](https://github.com/doitian/hc-inbox/commit/b00b4d274fe256f6c7287bf8d87ed5cbd11cc88d))
- Rework reviews to run plannotator-tui --gate in-place and deliver through the inbox ([f8391e9](https://github.com/doitian/hc-inbox/commit/f8391e9222f065b4ae7df3b23cdad51d0c3b7ad9))

## [0.5.0](https://github.com/doitian/hc-inbox/releases/tag/v0.5.0) - 2026-12-21

### Added

- Add mouse support to hc-inbox-tui ([34b627e](https://github.com/doitian/hc-inbox/commit/34b627e1e91ebc1abbe241ef6c2b3d7810daa0f8))

## [0.4.0](https://github.com/doitian/hc-inbox/releases/tag/v0.4.0) - 2026-12-20

### Added

- Add hc terminal details to TUI sender and recipient lines ([1a7b2a8](https://github.com/doitian/hc-inbox/commit/1a7b2a87d2cac4e460be4828731e570aeb4e8c67))
- Add participant icons and indent live terminal details in the inbox ([0e655c5](https://github.com/doitian/hc-inbox/commit/0e655c5600f489fc9fd3f9cf87a75916fe94d012))
- Add Ctrl+Y to copy an agent prompt for the selected inbox message ([90edcd1](https://github.com/doitian/hc-inbox/commit/90edcd1d7128d275395307102b7d7abcad5c8945))
- Add exact message counts by status to hc-inbox-cli ([c59a213](https://github.com/doitian/hc-inbox/commit/c59a2133d5ca5d740c4049612c09933bb511be89))

### Changed

- Rework inbox layout, action hints and message scrolling ([adce228](https://github.com/doitian/hc-inbox/commit/adce22808d5214483303d80c6db166e7d668b75e))

### Fixed

- Fix paired scrolling shortcuts and prevent modified keys from running inbox actions ([09754aa](https://github.com/doitian/hc-inbox/commit/09754aad7f0f7b9606f6071a56cf9c310606a3df))
- Fix accidental closure of question threads before answers are sent ([994960f](https://github.com/doitian/hc-inbox/commit/994960f4bd704eff2390e5f1de280c344f0b3e60))

### ⚠️ Breaking Changes

- Drop --on from hc-inbox-cli and hc-inbox-tui ([1cc7dd1](https://github.com/doitian/hc-inbox/commit/1cc7dd155a9d36048ae881f9b5c7348cb5ee3c17))

## [0.3.0](https://github.com/doitian/hc-inbox/releases/tag/v0.3.0) - 2026-12-19

### Added

- Add a weekly purge of done messages older than 30 days (#28) ([696a231](https://github.com/doitian/hc-inbox/commit/696a231f512256891826966478e0ea9f52bdf871))
- Add a bot-creator example bot ([ff8e55f](https://github.com/doitian/hc-inbox/commit/ff8e55f24eba866b39b44f460e045d22fb297c75))

### Changed

- Rework the TUI answer dialog to distinguish choices, notes and keyboard focus (#29) ([851b6a9](https://github.com/doitian/hc-inbox/commit/851b6a9357467c390e2e39d0eefaf3a85b50225c))

### Fixed

- Fix accidental submit when pasting into TUI text boxes (#30) ([55a7319](https://github.com/doitian/hc-inbox/commit/55a731969bbc3c5ab7237089ced1132e8f93cf83))
- Fix TUI answer form blocking blank free-text submission (#31) ([2f74c96](https://github.com/doitian/hc-inbox/commit/2f74c9641fc156cd88c606700f585100c5ee3b01))
- Fix long prompts and notes in the tui answer form (#32) ([ca93f31](https://github.com/doitian/hc-inbox/commit/ca93f314df4412059f2a8d768b2c046ebdc64986))

## [0.2.0](https://github.com/doitian/hc-inbox/releases/tag/v0.2.0) - 2026-12-19

### Added

- Add mise install task to deploy local binaries and restart the service ([47fcdc7](https://github.com/doitian/hc-inbox/commit/47fcdc772bb51acc256a931797f98f72e945c4c1))
- Add a Herdr space for bots (#13) ([8f41264](https://github.com/doitian/hc-inbox/commit/8f41264ef621db9e41d56676d784c7992508abfd))
- Add names for the Herdr bots space and each bot's tab (#14) ([c1dfb63](https://github.com/doitian/hc-inbox/commit/c1dfb63740445adce69aaf7fd17c57d2a5593340))
- Add a chat box to the TUI that sends text to agents picked with @ (#15) ([53b74a3](https://github.com/doitian/hc-inbox/commit/53b74a36a8b80c7eeca9cc649a5c19c6d6c02715))
- Add feed templates, title_lines, message urls and a TUI payload view (#17) ([6604593](https://github.com/doitian/hc-inbox/commit/660459372fcac9e4a4c603683210a6b5da121d96))
- Add pretty-printed JSON bodies and payloads to TUI reviews (#19) ([53023bd](https://github.com/doitian/hc-inbox/commit/53023bd5f2a074122628273376790b5bb8a83a8e))
- Add --markdown output to hc-inbox-cli list and show (#18) ([2d8298a](https://github.com/doitian/hc-inbox/commit/2d8298a32e4a09d4aaeb7451b78ae6c28f54d241))
- Add \[\[notify\]\] notifications through a command or Pushover (#20) ([bf386cf](https://github.com/doitian/hc-inbox/commit/bf386cff750830ccb85279c13a258b9e2163656b))
- Add session resume to hc-bot and an hc-bot reset command (#23) ([b4e3f40](https://github.com/doitian/hc-inbox/commit/b4e3f40c70c53cb74154b00d50afcf04d8042766))
- Add --on to hc-inbox-cli (one machine, streamed) and hc-inbox-tui (several) (#21) ([5d243b7](https://github.com/doitian/hc-inbox/commit/5d243b7af64f273b7cb3fd06c663d4a32dbd127d))
- Add question navigation, a tab-to-note box and auto-advance to the tui answer form (#24) ([b56e339](https://github.com/doitian/hc-inbox/commit/b56e3399a5f940edf2bbf7c89f92f84dca9b9f74))
- Add Windows support for the server, clients and service (#25) ([b09d0fc](https://github.com/doitian/hc-inbox/commit/b09d0fc170a9bdf8b3c17058ef37ab279d0080d2))

### Changed

- Rework notifications into throttled digests of messages pending for a while (#22) ([3bd8409](https://github.com/doitian/hc-inbox/commit/3bd84093d27ea84c1952ecfd25de329c6b5f09d7))

### ⚠️ Breaking Changes

- Fix deliver the user's answer or dismissal to the agent that asked (#26) ([9a3f728](https://github.com/doitian/hc-inbox/commit/9a3f728dd75a1957b86721da1502fef08bb96a69))

## [0.1.0](https://github.com/doitian/hc-inbox/releases/tag/v0.1.0) - 2026-12-18

### Added

- Add the workspace, CI, hc-inbox-proto and the hc-inbox-server core (#2) ([868252c](https://github.com/doitian/hc-inbox/commit/868252cc1b0eebf9ed1ccccd69b7691f4e8e7efd))
- Add hc-inbox-cli: publish, list, show, update, answer, reply, watch and --skill (#3) ([09e3b11](https://github.com/doitian/hc-inbox/commit/09e3b113480418c9c8135d68944814a783e2f8e0))
- Add server feeds: websocket, SSE, NDJSON and raw (#5) ([221497f](https://github.com/doitian/hc-inbox/commit/221497f4de6b2aceb7ccd40f6624d48397efb1c9))
- Add hc-bot: create bots and send them messages through hc (#4) ([cb6c65f](https://github.com/doitian/hc-inbox/commit/cb6c65f6de102801beb6a3cd37048ae01313533d))
- Add hc-inbox-tui: list, detail, answers, reviews, forward, done and dismiss (#6) ([8fa7431](https://github.com/doitian/hc-inbox/commit/8fa74318fbc97ebda779da408c235b05384ea943))
- Add hc-inbox-webhook: a Cloudflare Worker queueing webhooks for the server's feed (#7) ([3d4279d](https://github.com/doitian/hc-inbox/commit/3d4279d804dc0a6869bc57b0032aaea7b1ba0e51))
- Add an example Slack triage bot, hc-bot new --from, and require SOUL.md and bot.toml for a bot (#9) ([47b4397](https://github.com/doitian/hc-inbox/commit/47b4397e549df182ddd21377e0af5a4a5d4cf4b0))
- Add service install, a release workflow with binstall metadata, and an end-to-end test (#11) ([9a2eadd](https://github.com/doitian/hc-inbox/commit/9a2eaddc6acfa5cd25a77645046dc9295576e84e))

### ⚠️ Breaking Changes

- Add forward rules, reply delivery and hc-inbox-cli triage (#8) ([8df85f3](https://github.com/doitian/hc-inbox/commit/8df85f3d578434955b0800731029fcefbe4ef3ab))
- Rename a message's recipients to subscribers (#10) ([c2abebc](https://github.com/doitian/hc-inbox/commit/c2abebc17bde15dcf12e2edb0802f1349c487cf8))
