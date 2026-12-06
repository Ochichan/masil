# Agent Workspace implementation

This work implements the approved 44-feature workspace plan. The native terminal and provider UI remain the execution surface. Changes ship in tested, reviewable commits. This ledger records delivered behavior, not merely available helper functions.

The user requested a pause at the M-12 checkpoint on 2026-11-28. M-13 implementation has not started. Work resumed the same day. M-02 is now delivered. M-01 interrupted-layout resume is implemented and tested; a real-PTY check of its menu action and of other clients' focus remains before M-01 is marked delivered.

The [detailed Korean checkpoint and remaining-work document](/Users/ochi/Documents/Projects/masil/docs/public/agent-workspace-progress-2026-11-28.md) records delivered behavior, all remaining feature acceptance conditions, the M-13 investigation, validation and commit history at this pause.

## Product contracts

- Last-work restoration defaults on, with a persistent settings opt-out and a layout-only mode. Explicit commands, control clients, `-f`, and core-only installations retain their native behavior.
- A live server is reattached; a cold server restores supported native conversations through one durable launch authority. Unknown outcomes are reconciled before retry.
- Failed restore targets retain native references across autosaves. Shutdown and hibernation do not mean permanent task deletion.
- Composer drafts and queued prompts never send automatically on restore.
- Remote connectivity remains opt-in. Reconnection does not start remote daemons or steal focus/input ownership.
- Dictation and hibernation default off. Unsupported capabilities explain their limitations.

## Delivery sequence

- [ ] W00 기준 동작·공개 회귀 테스트
- [ ] W01 상태 소유권·식별자·설정 계약
- [ ] W02 자동 저장·저장본 관리
- [ ] W03 자동 복원·부분 실패 복구
- [ ] W04 통합 탐색·개인 작업 화면
- [ ] W05 초안·큐·프리셋
- [ ] W06 시작·배치·worktree 준비
- [ ] W07 상태·요청함·알림·복귀 요약
- [ ] W08 첨부·복사·검색·입력 편의
- [ ] W09 변경 검토·피드백·파일 복구
- [ ] W10 작업 관계·실패 반복 억제
- [ ] W11 호스트·재접속·모바일·다중 client
- [ ] W12 설정·테마·음성·절전
- [ ] W13 통합 검증·호환성·배포

## Feature acceptance ledger

`pending` means not yet delivered; existing implementation is reused where it satisfies the approved acceptance conditions.

| ID | Feature | Package | Status | Validation / commit |
|---|---|---|---|---|
| M-01 | 마지막 세션·에이전트 자동 복원 | W03 | in progress | Live/cold restoration, explicit-close exclusion, recovery UI and interrupted-layout resume connected; public gate 138. A real-PTY menu and client-focus check remains. |
| M-02 | 수동 저장 없이 최근 작업 자동 저장 | W02 | delivered | Snapshots read every pane up to 4096 apart from the 64-agent management bound, refuse mixed-generation captures and show failed automatic saves; public gate 125, cargo 1056. |
| M-03 | 복원 범위·제외 대상 설정 | W01 | delivered | Off/layout/agents, project/name exclusions, TUI/CLI persistence; public gate 77, session tests 31, settings tests 35, real PTY save/cancel. |
| M-04 | 복원 결과와 실패 항목만 재시도 | W03 | delivered | Read-only report, confirmed binding, failed-only retry, guarded named-client navigation and native menu; public gate 84 and PTY flow passed. |
| M-05 | 저장 시점 선택·이전 배치 복구 | W02 | delivered | Read-only preview, source and command counts, byte-digest confirmation, paged native menu; public gate 89 and narrow Korean PTY passed. |
| M-06 | 에이전트 대화 이력 찾아 재개 | W04 | delivered | Saved-reference/opt-in history public gate 103; focus boot correction validated by 24 Rust tests and three native navigation flows. |
| M-07 | 통합 Go To | W04 | delivered | Exact membership, host scope, read-only project/worktree aliases, stable async palette; final public gate 111, palette 14 and coordinator 86 passed. |
| M-08 | 최근 작업·뒤로/앞으로 | W04 | delivered | Profile-scoped Back/Forward/MRU, atomic namespace merge and stale-run skipping; public gate 113 and final release focused eight passed. |
| M-09 | 프로젝트·worktree 묶음과 고정 | W04 | delivered | Virtual groups, profile-scoped metadata/CAS and safe header selection; final public gate 114, real PTY profile/reopen flow and three legacy view tests passed. |
| M-10 | 사용자·기기별 보기 유지 | W04 | delivered | Versioned namespace/CAS, density, passive row-anchor restore and bounded exit; final public gate 119, UI224, state8/store15 and three legacy view regressions passed. |
| M-11 | 응답 필요한 에이전트로 바로 이동 | W07 | delivered | Incident-bound paging/traversal, cancellation and conditional read; public gate 120, UI244, store55, inbox4, native21, coordinator35, fleet9 and six legacy inbox tests passed. |
| M-12 | 작업 위치가 보이는 제목줄 | W04 | delivered | Identity-guarded host/agent/project/branch/cwd titles; public gate 123, location23, UI245, resident48, fleet9 and real PTY rendering passed. |
| M-13 | 작성 중 프롬프트 자동 보존 | W05 | pending | — |
| M-14 | 편집 가능한 후속 프롬프트 대기열 | W05 | pending | — |
| M-15 | 자주 쓰는 지시·명령 프리셋 | W05 | pending | — |
| M-16 | 파일·이미지 첨부와 원격 경로 처리 | W08 | pending | — |
| M-17 | 최근 출력·선택 영역을 문맥으로 복사 | W08 | pending | — |
| M-18 | 스크롤백 검색·외부 편집기 열기 | W08 | pending | — |
| M-19 | 상태 근거와 마지막 갱신 표시 | W07 | pending | — |
| M-20 | 통합 인박스의 읽음·다시 확인 | W07 | pending | — |
| M-21 | 조용한 알림과 정확한 작업 이동 | W07 | pending | — |
| M-22 | 자리 비운 동안의 변경 요약 | W07 | pending | — |
| M-23 | 지원하지 않는 동작의 이유·해결 안내 | W07 | pending | — |
| M-24 | 에이전트 첫 설정·진단 안내 | W06 | pending | — |
| M-25 | 이름 있는 에이전트 실행 프리셋 | W06 | pending | — |
| M-26 | 프로젝트 작업 배치 템플릿 | W06 | pending | — |
| M-27 | worktree 생성·기존 작업 열기 | W06 | pending | — |
| M-28 | 프로젝트 초기화·공유 파일 규칙 | W06 | pending | — |
| M-29 | 사용하지 않는 작업 정리 미리보기 | W06 | pending | — |
| M-30 | 터미널 안 변경 파일·diff 확인 | W09 | pending | — |
| M-31 | 파일·줄을 지정한 검토 피드백 | W09 | pending | — |
| M-32 | 작업 전 체크포인트·파일별 복원 | W09 | pending | — |
| M-33 | 부모·검토자·작업 의존 관계 | W10 | pending | — |
| M-34 | 반복 실패 재시도 차단 | W10 | pending | — |
| M-35 | 저장한 호스트를 한 목록에서 보기 | W11 | pending | — |
| M-36 | 호스트별 독립 재접속·상태 복구 | W11 | pending | — |
| M-37 | 폰 알림에서 해당 에이전트로 | W11 | pending | — |
| M-38 | 여러 client의 보기·입력 충돌 조정 | W11 | pending | — |
| M-39 | 검색되는 설정·바로 반영 | W12 | pending | — |
| M-40 | 읽기 쉬운 상태·자동 테마·정보 밀도 | W12 | pending | — |
| M-41 | 한국어 IME·prefix 입력 보정 | W08 | pending | — |
| M-42 | 검색되는 키 도움말·마우스 동등 조작 | W08 | pending | — |
| M-43 | 음성으로 초안 작성 | W12 | pending | — |
| M-44 | 유휴 에이전트 선택적 휴면 | W12 | pending | — |

## Verification

Baseline commit: `4a07fabdc17616874c79eaf6e2d5eb0734e74cc5`.

Public regressions run with `make test-ci`. Rust changes also run the relevant inline tests. Mobile changes run `npm --prefix mobile run typecheck` and `npm --prefix mobile test`; wire/relay changes run `make test-relay`. Full local tests require the baseline/benchmark environment described by the Makefile.

## Foundation checkpoint

- Workspace settings expose independent next-start restoration (`off`, `layout`, `agents`) and automatic snapshot saving (`off`, `on`). `masil-agent session policy` reports effective values; explicitly empty or invalid settings fail rather than selecting defaults.
- Snapshot format 2 identifies the machine, user and canonical server socket. Deduplication and automatic retention operate within that source. Legacy format 1 remains readable for explicit manual restore; manual snapshots are retained.
- Automatic writes re-read the save policy, including in already-running savers. Coordinator duties remain active when saving is disabled.
- Automatic startup restoration and first-run autosaver activation are not connected in this checkpoint. M-01 through M-05 are not complete.
- Baseline public gate: 13 tests passed. Session/policy Rust tests: 25 passed. Settings Rust tests: 27 passed. Updated public gate: 18 tests passed. New public storage regressions cover source isolation, retention, legacy reads, explicit/empty opt-out, and policy changes after a save.

## Live-server entry checkpoint

An implicit interactive `masil` invocation reattaches the session with the most recent attach time, without creating panes or restarting agents. Restore `off`, invalid/empty policies, `-f`, control clients, explicit commands, layer-off/core-only servers and a custom `default-client-command` preserve native behavior. `layout` and `agents` both reuse already-running sessions.

Five public startup tests cover these boundaries and switching the last attached session. The combined public gate passes 23 tests. Cold-server restoration and first-run automatic saving remain in progress.

## Reserved-pane recovery checkpoint

The core launch protocol now supports `mode: pane`. It requires a pane-local restore reservation, the expected server boot and PTY generation, and an inert empty pane without a process. It checks again immediately before spawning. Existing window/split launches and native respawn behavior remain unchanged.

Session snapshots retain provider/name/native session reference, original launch arguments and the observed boot/run/generation. Original launch arguments are held for inspection, never replayed during workspace resume: they may contain a one-shot prompt or print mode. The provider's native resume command opens the saved conversation.

Low-level recovery entry points are available for the startup orchestrator and targeted retries:

```text
masil-agent session --socket SOCKET slots SNAPSHOT
masil-agent session --socket SOCKET resume-slot SNAPSHOT INDEX PANE GENERATION
```

`slots` returns each native slot's reservation identity. `resume-slot` only launches into an already reserved empty pane. It does not create layout panes. Repeating an admitted request reads its durable receipt. A renamed live native conversation is reused instead of starting another process. Invalid placement input is rejected before recording a claim. Competing placement claims and late outcomes are fenced in a SQLite transaction.

An unresolved workspace journal pins its original snapshot across automatic retention and server restarts. Recovery admission and snapshot pruning share a private storage lock, so pruning cannot race the first pin. A busy autosaver defers pruning; a busy resume reports retry-before-effect.

Cold-server startup, automatic layout reservation, close/shutdown cause handling and default first-run autosave remain to be connected. This checkpoint does not complete M-01–M-05.

Reserved-pane checkpoint verification: `make test-ci` passed 34 tests. Rust session tests passed 27, operation-store tests 47, core-action tests 83, and the launch-filtered tests 17. The filtered sets overlap and are not a distinct-test total. Independent review findings about renamed live conversations, pin/prune races, competing placement claims and malformed placement admission were corrected and covered by regressions.

## Cold-start integration checkpoint

An implicit cold interactive launch now waits for final user configuration, then restores the newest valid snapshot for that machine/user/socket. Pending interrupted layouts keep their pinned source. Concurrent initial clients share one helper; disconnecting the first client does not cancel restoration. Empty workspaces create one native session. Failed or malformed helper reports use native startup without selecting a partial layout.

Native conversation slots start as inert panes. `layout` reserves them without starting agents; `agents` resumes them through the guarded durable launch. Every native reservation is journaled before releasing layout protection. Deferred or failed references and their original working directories survive subsequent autosaves. Ordinary shell commands and original one-shot provider prompts are not replayed. The most recently attached restored session is selected.

Changed workspaces save every five seconds by default without a manual save. Both a new saver and a surviving saver wait for final configuration. Turning saving off stops writes; enabling it in settings starts a saver when necessary. An explicit legacy `@masil-autosave` interval remains supported in minutes.

The bounded startup result is stored in `@masil-workspace-restore-report`. Explicit close/shutdown causes, interrupted-layout retry UI, exclusions, snapshot capacity limits and the remaining workspace features are still in progress. This commit does not mark M-01–M-05 complete.

Verification: `make test-ci` passed 51 tests on the final release build; session Rust tests passed 28 and settings Rust tests passed 27. All 10 upstream-comparison compatibility tests passed after building the baseline. Three local layer/autosaver regressions also passed. Independent review found no remaining blocking issue in this scope after correcting reference pinning, original-directory retention, snapshot time ordering and configuration-read races.

## Explicit-close persistence checkpoint

Explicit pane/window/session deletion, tree deletion, guarded agent close and unlink now queue a private closure-record helper. Its direct argv contains boot-scoped target identities and monotonic event sequences. The existing operation database commits batches atomically. The core waits for active and queued batches when the last session closes; each attempt has a 45-second limit and one retry. A terminal helper failure reports `@masil-workspace-close-error` and drops remaining pending records instead of delaying shutdown once per queued batch. The durability boundary is the last committed record, not a promise to persist through a failed disk or helper.

Snapshots capture the core boot, closure sequence, session/window IDs and stable window-link IDs. Link IDs follow moves, swaps, renumbering and group synchronization. Filtering uses actual destroyed panes and actual pane membership in removed links. Session/window audit records do not discard work that moved out before deletion. A later snapshot's sequence fence prevents an older unlink from suppressing a deliberately re-added link.

Every automatically created restore pane writes its source binding from the creation command's returned IDs. A close after restore but before another snapshot therefore excludes the corresponding original slot on the next restart. Unsaved moves can still restore at their last durable placement; their surviving work is retained. Graceful server teardown does not create explicit-close records, and capture checks the boot/teardown/closure fence before and after reading state and before publishing a snapshot.

Closure tests cover final-session exit, multiple helper batches, shared/grouped links, movement in both directions, moved/swapped link identity, relinking, malformed batches, boot reuse, and a SIGTERM-ignoring helper with a descendant. The public gate passes 71 tests; Rust session tests pass 28 and operation-store tests pass 49. Native compatibility tests also pass. This checkpoint leaves recovery UI, exclusions, retention limits and the remaining 44-feature acceptance work open.

After the final snapshot-link validation change, the rebuilt release passed 11 focused storage/closure tests, including native resume after an earlier shell slot is deleted and guarded agent closure before another snapshot. The latter regression is also included in the public gate. A separate 45-second fault test verified that timeout kills the isolated helper process group before retry.

## Restore exclusions checkpoint

Workspace settings now include project and agent-name exclusion lists. The TUI edits one entry per line with explicit Save/Cancel, keyboard navigation, mouse editing, and Unicode paste. CLI values are JSON string arrays:

```sh
masil-agent settings --set @masil-restore-exclude-projects '["/absolute/project"]'
masil-agent settings --set @masil-restore-exclude-agents '["builder"]'
masil-agent session policy
```

Projects match the directory and its descendants by path components, including symlink aliases and missing subdirectories. Similar sibling names do not match. Agent names match literally and case-sensitively. `[]` clears a list; `~` is not expanded. Lists allow up to 64 nonempty entries, 4096 bytes per entry and 32768 bytes of JSON. The complete quoted settings file must also remain within its 64 KiB read limit; a refused save preserves the previous readable file and reports that the runtime change was not persisted.

Exclusions apply on the next startup or native restore retry and never stop a running task. Excluded native slots retain their inert panes and original conversation references through autosaves and subsequent restarts. Ordinary shell layout remains. Startup rejects malformed explicit exclusions before creating layout, and each native resume reads them again before launch. Reports count exclusions separately from failures and include bounded slot/reason details. Existing durable receipts are retained when a policy holds a retry.

Independent review identified quoting expansion past the settings limit, wheel scrolling undone by redraw, and wide-character mouse coordinates after horizontal scrolling. Regression tests cover all three corrections. Session Rust tests pass 31 cases; settings tests pass 35. Five integration cases cover retained references, project boundaries, invalid configuration, live-run preservation and quoted persistence. A real PTY check covers mouse opening/cancellation, Korean bracketed paste and keyboard saving.

Final release validation: `make test-ci` passed all 77 public tests. The rebuilt binary also passed the real PTY settings flow. M-03 is delivered; the remaining feature ledger entries retain their existing status.

## Recovery report checkpoint

The Restore sessions menu now opens an Agent restore report with per-target details, refresh, guarded agent navigation and individual retries. English and Korean menus support keyboard shortcuts and mouse selection, with bounded paging. The CLI exposes `masil-agent session report` and `retry-recovery DIGEST INDEX BOOT` for the same state checks.

The report reads recovery targets and their current launch records together from the existing operation store, verifying the server's recorded store instance. Missing receipts are not silently replaced or adopted. Reading or refreshing never submits a launch. It distinguishes a provider-reported conversation from a merely requested session and never infers task completion from an idle screen. Unknown outcomes remain non-retryable; pre-admission failures and recorded no-effect refusals are retryable only while their original reserved pane and generation still match.

A retry re-reads state and then checks the selected snapshot digest and boot inside the existing recovery lock before using durable launch admission. A changed snapshot or server is refused. Working directories and native references remain tied to the original pinned snapshot even after an autosave. Navigation rechecks the observed run and uses the existing native boot/generation guard with the requesting client explicitly selected.

The multiple-client regression exposed a pre-existing native navigation issue: `display-message -p -c` did not evaluate its format in the named client's context. Native client resolution now selects the exact row from `list-clients`, preserving the selected client's pane, ID and view revision and refusing readonly or ambiguous clients.

This checkpoint retains recovery records conservatively. Interrupted-layout rebuilding and snapshot retention capacity remain separate unfinished work in M-01/M-02.

Validation: `make test-ci` passed 84 public tests on the final release build. Rust session tests passed 37, operation-store tests 50 and native UI tests 11. Existing sidebar focus and short restore-menu paging regressions passed. Real PTYs verified keyboard and mouse detail/retry/refresh/open flows and Korean report rendering. Review corrections require a provider-reported binding, preserve explicit client selection, and terminate menu option parsing before disabled labels. Native client resolution shipped separately as `c7e3016`.

## Interrupted layout checkpoint

A startup helper that dies while it builds the layout leaves the snapshot's layout row at `layout_pending` and autosave off. The report then shows a `layout` entry, and the Agent restore report offers "Finish layout restore" (key `l`). The CLI form is:

```text
masil-agent session --socket SOCKET resume-layout DIGEST BOOT
```

The core sets each restore pane's `@masil-restore-binding` tag (`workspace.<digest>.<slot>`) as it creates the pane: `new-session`, `new-window` and `split-window` accept `-U TAG`. `resume-layout` takes the startup lock and then the storage lock, and refuses a changed snapshot digest or server boot. It finds the panes the helper already made by their tags and creates only the missing ones. It refuses a window that holds an untagged pane, a pane from a later slot or a duplicate tag, and a session whose tagged panes sit in more than one session. Each refused native slot gets a held report row with its reason (`layout_window_changed`, `layout_window_index_in_use` or `layout_session_changed`) and keeps its reference. A whole window is arranged again only when the helper never marked it `@masil-restore-arranged`. A window a person moved to another index stays there.

A pane a person closes before the helper bound it is recorded as a `binding` closure keyed by its tag. A window whose first pane was closed this way does not come back. When the first pane of a session was closed in this boot and none of its tagged panes is left, resume checks the session that pane was created in. If that session is gone, the person closed it, and its never-created windows do not bring it back. If it still exists, holding only the person's own panes, its saved windows are refused with `session_changed` and their references are kept.

Resume launches an agent only for a slot whose launch was never admitted. A slot the helper already pinned or launched keeps its pane, generation and start key, so an unknown launch stays in the report and is never given a new key. A layout error keeps the stage `layout_pending`, keeps autosave off and exits non-zero with `layout_incomplete`. Otherwise the stage becomes `ready`, or `layout_partial` when a window was refused, and autosave resumes. A second resume reports `layout_absent`. When the server exits instead, the next cold start restores from the original pinned snapshot.

Tests cover adopting created panes while preserving unsent input in an unrelated session and that session's current window; a changed window; a window closed and a session closed before binding; a closed session whose saved first pane was closed in an earlier boot; a session the person kept with only their own window; a moved window; a helper killed while it registers a launched agent; a layout error; a waiting startup; restart after server exit; and a missing provider whose reference survives an autosave and resumes after a second restart.

Known limits: a close still queued in the core when resume starts may not be recorded yet, so that window can come back. After a session is closed and the server exits, the next cold start recreates that session's never-created windows. A real-PTY check of the menu action and of other attached clients' focus has not been run.

Validation: `make test-ci` passed 138 public tests on the release build. `cargo test` passed 1065 with one failure that predates this change (`api::scope::tests::every_cli_verb_is_classified`, the `locate` verb). Adversarial reviews found a relaunch after a pinned launch, closed panes coming back, moved windows being moved back, an error exiting 0, closures from earlier boots dropping a kept session, and the session check reading a slot the helper never created; each has a regression test.

## Snapshot preview and retention checkpoint

Selecting a saved workspace now opens a preview before restoration. It shows its timestamp, source, session/pane counts, ordinary command count and native resume count, followed by paged session/window/pane details. Missing working directories show the fallback explicitly. English and Korean previews keep provenance and both command counts visible on a 40-column terminal. Cancel leaves the workspace unchanged.

`session history` lists readable, corrupt, foreign and legacy snapshots with storage usage. `session preview NAME` reads without creating panes. Every preview page and `restore-reviewed NAME DIGEST` checks the SHA-256 of the exact file bytes that were parsed. A changed file requires a new preview. Confirmation restores the already checked snapshot, avoiding a second file read between confirmation and execution.

Automatic retention keeps at most 20 snapshots and 50 MiB per current source when unprotected candidates permit it. It always preserves the just-published snapshot and snapshots pinned by unresolved recovery. Manual, foreign, legacy and corrupt files are not automatically deleted. Protected data may exceed the limit; storage warnings report that condition. Retention runs only after a successful durable save, under the same lock as recovery pinning.

Validation: the final release passed all 89 public tests. Session Rust tests passed 49 cases, including retention ordering and protected budgets. Integration tests cover changed bytes after preview, corrupt/foreign/legacy listing, byte limits, native preview cancellation and confirmation, and an injected file-write failure that preserves the prior snapshot without pruning. Real PTYs verified mouse paging and a 40-column Korean preview with both command counts. Independent review's narrow-terminal finding was corrected and covered by regression tests. M-05 is delivered; interrupted-layout completion and discovery-limit handling remain open.

## Saved conversation search checkpoint

The Restore sessions menu now includes Conversation history. Search matches saved agent names, project paths, providers, titles and native references, including Korean initial-consonant matching. It reads only Masil snapshots for the current machine/user/server. A request examines at most 4096 directory entries, 128 snapshot files and 64 MiB of parsed input, returning at most 2048 unique provider/reference pairs. Limited scans, unreadable snapshots and excluded sources are reported. Provider-home searches are a separate explicit opt-in extension.

A selected entry carries its snapshot name, exact byte digest and pane index. Details, command copy and resume resolve that selection again, refusing changed or deleted snapshots. Copy writes a shell-quoted native resume command to the `masil-resume` buffer without pasting or sending it. The detail menu labels provider history as unverified; a saved reference does not prove the conversation still exists.

History resume uses a boot-pinned operation key, the existing launch lock and durable admission. It reuses a running conversation even after a rename or loss of its saved directory. A conflicting reported conversation refuses admission. Reuse itself receives a durable receipt, so replaying the same selection after that agent closes cannot launch another process. A fresh explicit selection can reopen a proven closed conversation. Matching or indistinguishable unresolved starts block another operation key.

Native launches contain only the provider's resume arguments. The coordinator validates the saved-directory digest, admitted canonical directory, full prepared executable/argv, managed wrapper and execution environment, including the directory identity and sandbox profile. Original one-shot prompts and launch arguments remain unused. Navigation rechecks the resulting boot/run and uses the requesting client's guarded focus path.

English and Korean native menus provide search, paging, details, copy, resume/open and cancel. Search passes user input as a separately shell-quoted argument. Reopening the prompt preserves literal hashes, percent signs and commas across tmux's format and time expansion, and option-like queries remain positional data.

Validation: the final release passed all 99 public tests, 55 session Rust tests, 11 durable-operation tests and 84 coordinator-action tests. Two existing mouse save/restore tests passed. New integration cases exercise concurrent replay, renamed and conflicting native sessions, changed/deleted history, absent directories, unknown outcomes, post-close reuse receipts, bounded discovery, literal search reopening and option-shaped pagination. The 40-column PTY covers English search/copy and Korean details/resume. Review findings about format execution, request identity, durable reuse, launch environment/executable binding and pagination were corrected. Two PTY assertions were changed to wait for complete asynchronous menu output; the existing report navigation case then passed 12 consecutive runs before the final public gate. M-06 remains in progress until the opt-in provider-history reader is connected and validated.

## Opt-in provider history checkpoint

Conversation history now offers a Provider history chooser. Selecting Claude reads `~/.claude/projects`; selecting Codex reads `~/.codex/sessions`. Opening the ordinary workspace list does not scan either location. CLI users can opt in with `session provider-conversations claude QUERY` or `session provider-conversations codex QUERY`. Other providers return an unsupported-reader explanation; their Masil-saved native references remain available through the ordinary list.

The reader visits at most 4096 directory entries, chooses at most 128 recent candidate files and reads at most 64 KiB per header, with an 8 MiB total limit. It reports limited and unreadable results. It checks Claude session metadata against the filename and reads Codex's session metadata directly. References pass the existing provider resume validation; directories must be absolute, bounded and free of control characters. Observed symlinks and nonregular files are rejected. Nonblocking opens and descriptor type checks prevent a FIFO replacement from hanging a read. These checks are not a claim of filesystem isolation against concurrent changes by another process with the same user permissions.

A selection binds the provider, relative source path and exact bounded header bytes. Details, copy and resume read and validate that selection again. Missing or changed files cannot silently select a different conversation. A provider-file result states that the local history exists while its live binding remains unverified. Resume goes through the same durable admission as Masil-saved references and never replays the source prompt.

The chooser and provider lists preserve source and search text through paging, Search and Back. Both lists expose Ctrl-N/Ctrl-P page shortcuts. Provider titles are shown with a provider prefix, so titles beginning with a dash remain selectable instead of becoming disabled native-menu labels.

Validation: the final release passed all 103 public tests. Session Rust tests passed 62, including six filesystem-reader cases, and the updated menu tests passed four cases. Public integration tests cover explicit-only discovery, Claude/Codex metadata, unchanged provider files, durable native resume, changed/deleted selection, unsupported readers, invalid references, symlinks/FIFOs and the 40-column chooser/copy/resume flow. The review finding about dash-prefixed titles is covered by the native chooser test. A shared focus boot-identity race found while planning M-07 remains a separate correction before M-06 is marked delivered.

## Focus boot identity correction

Focus now carries the caller's original server boot through the coordinator and its reconnect retry. The coordinator refuses a different connected boot before allocating a ticket, waiter or dispatch. A retry refreshes only the client ID and view revision. Reused pane/client numbers in a restarted server therefore cannot turn an old navigation request into a valid selection.

The focus-filtered Rust suite passed 24 tests in the integrated tree. The isolated implementation also passed all 86 coordinator-action tests and 12 native UI tests. The rebuilt release passed named-client recovery navigation, saved-conversation search/copy/resume and external-provider chooser/resume in real PTYs. M-06 is now delivered. M-07 still requires its typed navigation inventory and palette routes.

## Exact window membership focus checkpoint

The core focus target can now include `session_id`, `window_id` and `window_link_id` together. The link uses the native `l<N>` identity. Admission and application verify the exact session/link/window/pane relationship before selecting it. Pane-only focus retains its existing behavior. Membership fields on other actions, partial tuples and malformed IDs are refused.

Client view revisions now distinguish two links to the same window within one session. A queued focus cannot overwrite a later manual link selection while presenting the old revision. Moves transfer stable link identities before publishing the destination view, including each grouped peer's identity. Same-session moves and reindexing therefore preserve an unchanged view revision. A cross-session move refuses the old locator while that membership is absent; moving the preserved link back is valid. Unlinking and relinking creates a different link identity.

Validation: `make test-ci` passed all 108 public tests on the integrated core and agent. The isolated core suite passed 24 tests, including five new membership cases; relevant grouped/move closure regressions passed. Review's transient move-revision finding was corrected by transferring IDs before selection, with pre-move revision checks for both the source client and a grouped peer. The ledger slot size is unchanged. The Rust navigation inventory and palette still need to use the new exact-membership target; this checkpoint does not complete M-07.


## Unified Go To integration

The desk's `:` palette searches agents, session/window memberships, panes, working directories, known projects/worktrees and configured hosts. Local membership loading and local registry reads run independently of endpoint polling. Late endpoint agents append without changing the identity or relative order of existing matches while typing. Every palette opening has a request ID, so an earlier opening's response cannot fill a later one. Asynchronous additions cancel a pending mouse press before the row positions change.

Agent selections retain the listed pane, server boot, PTY generation, run and endpoint configuration identity. Local navigation retains the exact session/window/link identity and resolves a moved link to its current index before guarded focus. Host selection scopes the palette to that exact endpoint key; Escape or Backspace on an empty query returns to all results. Selecting a local host also shows local membership aliases. A stale selection cannot silently become a same-name replacement run.

`masil-agent agent --socket SOCKET locate [QUERY] [--limit N]` exposes the local membership inventory. It preserves separate links to the same pane, validates stable IDs and active flags, supports the existing Korean matcher and reports truncation. The native source is bounded to 2048 accepted memberships, and the CLI returns at most 200 matches.

Known worktrees are read from the existing private registry through a read-only connection with a 200 ms busy timeout and a 512-row limit. Absent registries stay absent; no database creation or schema migration occurs. Project/worktree aliases focus only a currently listed live pane under the registered path. Entries without one explain that there is no live pane; this chooser does not launch work. Creating or reopening inactive worktrees belongs to M-27.

The core focus path guards membership through sidebar zoom restoration. A compatibility native path refuses exact focus from a zoomed owned sidebar before invoking resize hooks, because those hooks can change the membership before a queued switch. Ordinary guarded native focus remains available when no zoom restoration is needed.

Validation: the final release passed all 111 public tests. The UI/native suite passed 170 tests (two existing ignored cases), followed by the final 14-test palette slice covering the added mouse and ranking regressions. Navigation/registry tests passed 12, inventory tests passed eight, and coordinator-action tests passed 86. New real-terminal cases cover linked membership inventory, move/rename identity preservation, session-active-window focus, and refusal before a compatibility zoom hook. Review findings about queued zoom hooks and asynchronous mouse-row replacement were corrected. Typing before inventory completion is covered by a relevance-order regression, with exact labels winning equal-score matches. M-07 is delivered; M-08 and later workspace features remain separate work.


## Navigation history integration

The desk records confirmed navigation to a native membership or managed agent. `Alt-Left` and `Alt-Right` traverse Back and Forward; the Go To palette exposes the same actions and Recent entries for keyboard or mouse use. The first visit captures the requesting client's actual current membership through `list-clients`, including duplicate window links. History actions never start a provider, submit a prompt or replay input.

The timeline holds at most 32 entries and 3072 serialized bytes. A separate bounded index order tracks actual recent use, so Back/Forward updates Recents without destroying the forward branch. A new destination after Back removes the unused forward branch. Native locators retain boot/session/window/link/pane/generation; agent locators retain endpoint identity, boot/pane/generation/run. Missing native memberships and local runs that no longer match a fresh inventory are skipped before dispatch. Once focus is attempted, a refused or unknown result stops traversal rather than trying another effect.

Stable terminal profiles keep the history in the existing operation store's UI JSON. Compact sidebars and terminals without a stable profile keep only the current desk's memory. Desk fields and navigation history merge in an immediate transaction that rereads the latest row, preserves unrelated keys and the separate saved-view column, and enforces the existing 4096-byte total limit. Corrupt state and revision conflicts refuse writes without replacing it.

A navigation operation holds the desk's history guard from before focus through its confirmed receipt and save. It reads the expected durable revision before focus; another desk's intervening save causes a visible save failure without repeating the navigation. Failed persistence does not turn a completed focus into a retry. A subsequent operation reloads the durable revision. Recents are snapshotted when the palette opens, so background saves do not move the selected row.

Validation: the public gate passed 113 tests. The navigation filter passed 24 Rust tests, preference tests passed 11, and the UI/native suite passed 176 (two existing ignored cases). A subsequent saved-scroll correction passed all nine client-view unit tests: restored scrolling now waits for populated viewport measurement instead of using the empty frame's one-row height. The final warning-free release passed five native navigation/history cases and three existing client-view PTY cases. They cover reconnection, Back/Forward, closed-work skipping, a replacement process in the same PTY, filter/selection restoration, exit-time saving and unstable profiles. A receipt-wait race in the replacement-process test was corrected to wait for its exact destination; that case then passed five consecutive development runs. M-08 is delivered.

## Project and worktree groups

The desk's command palette offers Group by project, Group by worktree and Ungrouped agents. A group header can be pinned, collapsed, renamed for display or reordered among pins. Enter or a mouse click toggles its disclosure; the context menu and palette expose the same actions. These actions change presentation metadata only. They do not rename or rearrange native windows, change worktree records, or restart agents.

Local groups use the existing registry and the longest matching repository or active worktree path. Worktree keys include the registry instance, so replacing the registry cannot bind an old pin to a reused numeric ID. Remote groups use endpoint configuration fingerprints and never match local paths. Independent registry and endpoint read status distinguishes confirmed missing groups from temporarily unavailable catalogs. Forget removes only a missing group's saved pin and display preferences.

Group metadata has its own version and compare-and-set revision inside the existing per-profile UI record. Desk, history and group writes preserve their sibling namespaces. The shared record is bounded to 16 KiB, including an 8 KiB group namespace with at most 32 preferences and 32 pins. A desk resolves its persistence profile once and shares that result with history and grouping. Unstable and compact clients keep group changes in memory.

Collapsing a group retains the prior agent as a latent selection, while the active header cannot send agent commands. Expanding restores that selection. Go To can reveal an agent temporarily without changing the saved collapse preference. Passive inventory refreshes preserve the scrolled row; explicit navigation uses measured row heights to keep the selected row visible. Group menus and palette actions retain the original group identity and revision. Agent-scoped plugin panels close when their captured run or endpoint context changes.

Validation: the warning-free release passed all 114 public tests. The UI suite passed 205 tests with two existing benchmarks ignored before the final rendering corrections; the final renderer and palette slices passed 25 and 15 tests. Store tests passed 13, registry tests 14 and pure group-state tests six. The real PTY test covers mode selection, collapse/expand, pin/rename, narrow rendering, separate profiles, collapsed reopen and unchanged native/worktree/agent identities. Three existing client-view PTY regressions also passed.

## Per-terminal desk view

The desk retains its filter, selected agent, scroll position and density for the terminal profile bound when it opens. Density: Auto preserves responsive sizing, Dense reduces spacing, and Comfortable gives agent rows more room. Density is independent of sidebar mode. The footer distinguishes terminal-backed preferences, temporary views, unsaved changes and save failures.

The authoritative `desk_state` namespace has a strict version and revision. A new desk can read valid legacy flat preferences; its first deliberate save writes only the new namespace. Older desks can keep updating their legacy fields without overwriting the authoritative record. History, groups, saved list-view configuration and unknown sibling fields remain intact. Unsupported or corrupt state stays unchanged while the current desk remains usable.

A conflicting save refreshes the internal durable comparison baseline without changing the user's live view. It does not retry that save automatically. A new deliberate state change can save against the refreshed revision. Temporary read failures retry only the read; corrupt data disables writing. Quitting does not release the conflict barrier, including when an outstanding write first reports its conflict during shutdown.

Scroll restoration uses the saved visual-row identity when available, independently of an offscreen selected agent. It waits for initial inventory and group discovery, and deliberate input cancels pending restoration. Hover does not. Explicit navigation still reveals the complete selected row after measuring row heights.

After restoring the terminal, the desk waits at most three seconds to confirm outstanding/final preference writes and at most one further second for runtime shutdown. An unconfirmed write is reported and is not resubmitted. A write that already started may finish during shutdown; reopening reads the authoritative record. Terminal and save failures are both reported when they occur together.

Validation: the warning-free release passed all 119 public tests. The UI suite passed 224 tests with two existing benchmarks ignored; strict state tests passed eight and store tests 15. Five new real PTY cases cover separate profiles, same-profile conflict and deliberate retry, corrupt raw-state retention, temporary views and offscreen scroll restoration. Three local legacy view tests also passed after their reader was adapted to the versioned namespace.


## Attention navigation checkpoint

The desk's command palette offers Needs attention, Next attention and Previous attention. `u` and `U` move through current incidents; `[` and `]` page the attention list. Unresolved approval, question and blocked events remain in this list after reading. Unread results and errors leave after reading. A provider's resolution removes its request; ordinary idle does not imply success.

`agent inbox attention` exposes the same read-only predicate with `--after`, `--before`, `--limit`, `--ceiling` and `--instance`. Each navigation captures a sequence ceiling and traverses pages of up to 100 records across the retained inbox. New arrivals do not extend that traversal. Selection carries the store instance, incident ID and sequence, source, pane and run. Re-arming an event or replacing the store cannot silently substitute a different incident. Offline remote incidents remain selectable and readable; opening or answering requires the captured endpoint identity to remain available.

Navigation only focuses a pane. It neither marks the incident read nor sends provider input. Local validation reads current identity without recording observation changes. Remote verification uses the existing authenticated read path, which may record genuine provider observations. The run is checked at final preflight; native focus guards server boot and PTY generation. A process replacement after that check may receive focus, but this path sends no text. A later answer validates its own request separately.

Only one attention traversal runs at a time. Later deliberate selection cancels requests that have not been submitted, including retries after a coordinator busy refusal. A submitted focus still waits for its receipt; an outdated receipt cannot replace a newer selection. Confirmed focus enters navigation history. A connection window created before cancellation retains its marker for reuse. Unknown focus outcomes stop traversal. On exit, the terminal is released before waiting up to 15 seconds for active attention bookkeeping and receipts; a timeout reports the outcome as unconfirmed.

Single-event read actions verify the displayed incident transactionally. In attention mode, mark-all uses the captured page snapshot ceiling rather than only the first 100 displayed records. Confirmation captures both the sequence fence and store instance, so a replacement store cannot consume an old confirmation. Reading is separate from resolving or approving a provider request.

Validation: the final warning-free release passed all 120 public regressions, including the 106-incident PTY flow. Rust suites passed 244 UI tests (two pre-existing ignored), 55 operation-store, four inbox, 21 native UI, 35 coordinator and nine fleet tests. Six existing inbox UI regressions also passed. Independent review corrections cover offline rows, cancelled connection bookkeeping, bounded exit, empty-page reversal and stale rows during mode changes. M-11 is delivered.

## Workspace location titles checkpoint

Pane borders now show a host and agent identity before optional project, branch and working-directory text. Local enrichment comes from bounded Git discovery; remote paths remain display text and never enter local Git or filesystem lookup. The selected agent's desk inspector uses the same cell-aware formatting. Compact, normal, wide and full variants preserve Unicode graphemes and bound individual input fields.

Derived titles live in separate pane options. Masil never writes `pane_title` or renames a window for this feature. A custom pane title remains authoritative, with a host prefix. Native templates style-quote manual titles, commands, paths and derived labels, so strings resembling jobs or control-region markup remain text. Optional float controls yield room to the location on narrow enriched borders; the existing pane menu retains the action.

Local publication and rendering check server boot, PTY generation, current foreground provider/process, managed metadata and cwd. The new `masil_pane_agent_id` format reads the current process rather than retained registration metadata. Runtime-wrapper changes therefore hide obsolete labels. The core also recognizes Kilo's `.kilo` compiled child. Remote connection labels bind to the existing connection marker and local pane identity, and refresh when a connection is created or reused. They remain last-observed context after the desk closes; no new remote poller is started.

The local cache retains at most 128 entries and four pending jobs, with a 30-second positive/negative TTL. Git subprocesses share a 500 ms deadline and a 16 KiB output bound. Completion and expiry schedule an identity-only display refresh, without screen capture or tracked-state changes just to update a title. The resident's answers-only scope also applies to this refresh. Short-lived CLI commands only use cached information or a cwd fallback; they never admit background filesystem discovery that could delay their exit.

Managed entrypoints normally enable the existing resident. If background watching is disabled and no desk is open, project/branch enrichment is unavailable. A plain native pane that never started a coordinator still shows local host, provider-or-command and cwd through native formats. This fallback starts no service. When Git is missing, unavailable or detached, the title omits unsupported metadata or identifies the detached state instead of inventing a branch.

Validation: the warning-free release passed all 123 public regressions. Rust suites passed 23 location, 245 UI (two existing ignored), 48 resident and nine fleet tests. Nine legacy title tests and the final-release real PTY rendering case passed. Coverage includes 34/80/120-column layouts, Korean and oversized graphemes, manual titles containing format-like text, stale ownership, no-desk branch changes and native fallback without a coordinator. Test teardown now waits for private-socket helpers to finish their final writes before removing the fixture directory; the final portability correction passed six focused cases, including a helper executable path with spaces and an apostrophe. M-12 is delivered, and implementation is paused here at the user's request.

## Autosave completeness checkpoint

Snapshots no longer depend on agent management's pane bound. Above 64 panes, the old capture failed as a whole and silently, so no automatic save happened at all. Now one listing reads native identities for every pane, up to 4096 per server, with no screen capture or writes. A larger server is refused rather than saved in part. Pane listings may print up to 4 MiB; other native commands keep the 256 KiB limit. Foreground identification runs `ps` in chunks whose tty argument stays within 4096 bytes, and all panes on one tty share a chunk.

The agent management bound now counts agent panes only: a foreground provider or its registration, as `resolve_pane` decides. Shells do not count. Collection, identity reads, location titles and layout plans refuse a server with more than 64 agent panes with `too_many_agents`. Layout plans count existing agents with the same identification and also refuse to take a server past 4096 panes. Doctor counts agent panes the same way and warns above either limit.

A capture compares the session, window, link, pane and PTY-generation structure before and after it reads identities. It also checks every live native reference against the pane's boot, PTY generation and foreground process group. Held references from failed restores are exempt and kept. A changed workspace is not saved; the saver retries at the next 5-second check and reports only after three consecutive races. Other failures are reported at once in `@masil-workspace-save-error`, cleaned and cut to 240 characters. The option is written only when its value changes, is cleared by the next successful save, and is re-read after a server restart. `session policy` returns it as `save_error`, and the snapshot menu shows it as a literal disabled row.

Validation: the 125-test public gate passed, including the new bound test: two reported agents plus 66 shell windows and a linked window, an automatic save keeping both native references, then a cold restart that resumed both agents with the layout complete. The deduplication test now waits for the new window's automatic rename, which lands about half a second after start and is a real workspace change. The save-error test passed with an unwritable snapshot directory and its recovery. Cargo passed 1056 tests, with three ignored; `api::scope::tests::every_cli_verb_is_classified` fails on aca4ff5 already because `locate` is unclassified. Two `test_managed_agents` cases outside the gate list fail on aca4ff5 as well, under the current machine load.
