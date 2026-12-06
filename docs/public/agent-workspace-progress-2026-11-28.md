# Masil Agent Workspace 진행 현황과 재개 계획

- 기준일: 2026-11-28
- 기준 브랜치: `feat/agent-workspace`
- 제품 코드 기준 커밋: `718c2a5`
- 상태: M-12까지 구현·검증·커밋한 뒤 사용자 요청으로 일시 중단. 2026-11-28 재개 후 M-02, M-01 완료. 2026-11-29 M-13, M-14 완료

이 문서는 지금까지 구현한 사용자 기능, 검증 근거, 남은 작업, 다음 작업자가 알아야 할 실행 경계를 정리한다. 이 문서를 작성하면서 제품 구현을 다시 시작하지 않았다. 아래의 재개 순서와 미확정 설계는 다음 구현을 위한 제안이다.

문서 찾기:

- [현재 위치](#1-현재-위치)와 [사용 가능한 흐름](#2-지금-사용할-수-있는-흐름)
- [완료한 M-03–M-12](#3-완료한-기능-상세)
- [M-01·M-02의 남은 조건](#4-기본-흐름은-있지만-완료하지-않은-두-기능)
- [유지할 실행·저장 계약](#5-다음-기능이-반드시-유지해야-할-계약)
- [M-13 사전 조사](#6-m-13-착수-전-조사-결과)
- [M-13–M-44 기능별 작업](#7-m-13부터-m-44까지-남은-기능별-작업)
- [권장 재개 순서](#8-재개-시-권장-순서)
- [검증과 재현 명령](#9-검증-결과와-재현-지점), [커밋 기록](#10-커밋별-변경-기록), [재개 체크리스트](#11-다음-작업-시작-체크리스트)

## 1. 현재 위치

승인한 범위는 M-01부터 M-44까지 44개 기능이다. 현재 완료는 M-01부터 M-14까지 14개다. M-02와 M-01은 재개 후 2026-11-28에, M-13과 M-14는 2026-11-29에 완료했다. M-15부터 M-44까지 30개는 이 계획의 완료 기준으로 아직 미완료다.

미완료가 기존 기능 자체의 부재를 뜻하지는 않는다. 큐, worktree, 파일 diff, 알림, 모바일 연결, 음성 입력 등의 기반은 이미 있다. 이번 계획은 이 기반을 사용자 진입점, 상태 보존, 충돌 처리, 원격 식별자와 연결하고 완료 조건을 검증하는 작업이다. 기능 개수만으로 남은 개발 시간을 산정하지 않는다.

중단 시점의 제품 변경은 모두 커밋했고 작업 트리는 깨끗했다. 최신 제품 커밋은 `718c2a5 feat(workspace): show guarded project and branch location titles`다. M-13은 조사만 했으며 구현하지 않았다. 전체 계획 완료, 설치된 사용자 실행 파일 갱신, 배포 완료를 의미하지 않는다.

### 기준 문서

- [원래의 44개 기능 구현 계획](/Users/ochi/Documents/Projects/masil/docs/design/agent-workspace-implementation-plan-2026-11-27.md): 기능 범위와 완료 조건의 근거.
- [원래 계획의 구조화 데이터](/Users/ochi/Documents/Projects/masil/docs/design/agent-workspace-implementation-plan-2026-11-27.json): 기능 ID, 의존 묶음, 구현 단계, 테스트 후보.
- [누적 구현 기록과 완료 상태](/Users/ochi/Documents/Projects/masil/docs/public/agent-workspace.md): 각 커밋 시점의 실제 구현과 검증 결과.

누적 기록의 앞부분에는 당시 미완료였던 내용이 남아 있다. 예를 들어 초기 checkpoint의 “자동 복원 미연결”은 현재 상태가 아니다. 현재 상태는 해당 문서의 기능별 ledger와 이 문서의 기준 커밋을 따른다. 원래 계획의 파일 후보 역시 실제 구현 파일과 다를 수 있다.

## 2. 지금 사용할 수 있는 흐름

1. 일반적인 `masil` 재진입에서 서버가 살아 있으면 마지막 세션에 붙는다. 서버가 종료됐다면 저장된 배치와 지원되는 native 대화를 복원한다. 복원은 기본 활성화되고 설정에서 끄거나 배치만 복원할 수 있다.
2. 프로젝트 또는 에이전트 이름을 복원 제외 목록에 넣을 수 있다. 현재 실행 중인 작업을 종료하지 않고 다음 시작·복원 재시도에 적용한다.
3. 복원 결과에서 실패, 제외, 확인 불명, 실제 대화 확인을 구분한다. 실행 전 실패가 확인된 항목만 재시도한다.
4. 이전 저장본을 미리 보고 배치를 복구하거나, 저장한 대화를 검색해 기존 실행으로 이동 또는 native resume한다. 외부 Claude·Codex 이력 조회는 명시적으로 선택했을 때만 한다.
5. Go To에서 작업을 찾고 정확한 세션·창 연결로 이동한다. 최근 작업, 뒤로/앞으로, 프로젝트·worktree 그룹, 고정·접기와 개인별 보기 상태를 유지한다.
6. 응답이 필요한 사건을 순회한다. 읽음, provider의 해결, 실제 agent 이동을 별개로 처리한다.
7. 제목줄과 선택한 agent 정보에서 host·agent·프로젝트·브랜치·cwd를 확인한다. 사용자가 직접 정한 제목은 유지된다.

자동 복원·저장의 일반 경로와 중간에 끊긴 배치 복구는 작동한다. 아래 M-01의 실제 PTY 확인은 아직 남았다.

## 3. 완료한 기능 상세

### M-03. 복원 범위와 제외 대상 설정

- 복원 정책 `off`, `layout`, `agents`와 자동 저장 `off`, `on`을 독립 설정으로 제공한다. 복원을 꺼도 현재 작업을 종료하거나 저장본을 삭제하지 않는다.
- 프로젝트 경로와 에이전트 이름 제외 목록을 TUI·CLI에서 편집하고 저장한다. 프로젝트는 하위 디렉터리까지 경로 구성 요소 단위로 비교한다. 비슷한 이름의 이웃 경로는 제외하지 않는다.
- 제외된 native 대화 참조는 저장·재시작 후에도 남는다. 제외 해제 뒤 다시 복원할 수 있도록 보존한다.
- 명시적으로 빈 값이나 잘못된 설정을 기본 ON으로 해석하지 않는다. 설정 파일은 인용 처리 후 전체 크기도 검사한다. 마우스 휠, 한글 붙여넣기, 가로 스크롤 편집을 검증했다.
- 주요 커밋: `00bb00b`, `02ec8bb`. 완료 시 공개 테스트 77개와 실제 PTY 설정 저장·취소 흐름을 통과했다.

사용 예:

```sh
masil-agent settings --set @masil-restore-exclude-projects '["/absolute/project"]'
masil-agent settings --set @masil-restore-exclude-agents '["builder"]'
masil-agent session policy
```

### M-04. 복원 보고서와 실패 항목만 재시도

- 복원 대상을 개별 상태로 표시하고 실패 이유와 가능한 다음 행동을 제공한다. 조회만으로 새 저장소를 만들거나 복원을 실행하지 않는다.
- 요청한 session ID가 기록됐다는 사실만으로 대화가 확인됐다고 표시하지 않는다. 실행 중인 provider가 보고한 binding과 저장 참조가 일치해야 확인된 상태로 본다.
- 실행 여부가 불명인 요청은 새 실행으로 다시 보내지 않는다. 같은 operation의 결과를 확인하고, 실행 전 실패한 대상만 재시도한다.
- “에이전트 열기”는 요청한 client와 현재 대상 identity를 확인하고 이동한다. 다른 terminal을 임의로 바꾸지 않는다.
- 주요 커밋: `c7e3016`, `4bd7a36`. 완료 시 공개 테스트 84개와 실제 보고서·재시도·이동 흐름을 통과했다.

### M-05. 저장본 선택, 미리보기와 보관 한도

- 저장본의 출처, 시각, 배치, 일반 명령 수, native resume 수를 확인한 뒤 복원한다. 손상되거나 다른 서버의 저장본도 상태를 구분해 표시한다.
- 미리 본 파일의 digest와 실제 적용할 파일을 비교한다. 확인 이후 파일이 바뀌면 기존 확인으로 복원하지 않는다.
- 자동 저장본에는 개수·용량 보관 정책을 적용한다. 수동 저장본과 미해결 복구 대상이 참조하는 저장본은 별도로 보호한다.
- 40열 한글 화면에서도 출처와 두 종류의 명령 수를 읽을 수 있도록 미리보기를 보완했다.
- 주요 커밋: `c56aae6`. 완료 시 공개 테스트 89개, session 테스트 49개와 좁은 화면 PTY 검증을 통과했다.

### M-06. 저장한 대화 검색과 안전한 재개

- Masil이 저장한 native 대화 참조를 검색하고, 재개 명령을 복사하거나 대화를 연다. 이미 실행 중인 같은 대화가 있으면 그 실행을 재사용한다.
- 외부 provider 저장소 조회는 사용자 선택에 따른 opt-in이다. 이 단계에서 추가한 외부 이력 reader는 Claude와 Codex다. native resume 지원 provider 수와 외부 이력 조회 지원 범위는 다르다.
- 선택 시 저장 참조·파일·현재 boot를 다시 확인한다. 삭제·변경된 파일, 잘못된 참조, symlink/FIFO를 통한 우회 등을 거절한다.
- 검색 문자열은 메뉴와 prompt의 각 확장 단계에서 안전하게 전달한다. 옵션처럼 시작하는 검색어, `#(...)` 형식 문자열, `-`로 시작하는 제목을 회귀 테스트로 다룬다.
- 중복 대화 검사에는 실제 보고된 ID와 보존된 요청 ID를 모두 고려한다. 이미 실행 중인 대화를 재사용한 결과도 operation의 최종 결과로 남긴다.
- 주요 커밋: `874831c`, `16473d6`, `1068b00`. 외부 이력까지 공개 테스트 103개를 통과했고, focus의 원래 boot 유지 보정 후 native 이동 흐름도 검증했다.

### M-07. 통합 Go To

- agent, 세션·창·pane 연결, host 범위, 프로젝트·worktree 별칭을 기존 팔레트에 연결했다. 한글 검색과 비동기 목록 갱신에서도 선택 대상을 유지한다.
- 같은 window가 여러 세션에 연결됐거나 한 세션에 중복 연결됐을 때도 사용자가 고른 membership으로 이동한다. session/window/pane 숫자만으로 다른 연결을 추측하지 않는다.
- 이동 요청은 원래 boot, PTY generation, stable window-link ID와 client view revision을 유지한다. 재접속이 오래된 대상을 현재 boot의 대상처럼 바꾸지 않는다.
- link ID를 유지하는 이동·재번호 지정은 허용하고, 제거 후 새로 만든 연결은 이전 선택으로 열지 않는다. 사용자가 이미 다른 연결을 선택했다면 오래된 요청은 거절한다.
- 주요 커밋: `7d245e8`, `4bf8c21`. 완료 시 공개 테스트 111개, 팔레트 14개, coordinator 86개와 실제 연결 이동 테스트를 통과했다.

### M-08. 최근 작업과 뒤로/앞으로

- 안정적인 terminal profile별로 Back/Forward와 최근 작업을 저장한다. 닫혔거나 run이 바뀐 대상을 재확인하고 안전하게 건너뛴다.
- 실제 focus 결과가 확인된 이동만 기록한다. 기록 저장 실패가 이미 완료된 이동의 자동 재실행으로 이어지지 않는다.
- 다른 client와 revision이 충돌하면 저장 실패를 표시한다. 다음 명시적 행동은 최신 저장 상태를 다시 기준으로 삼는다.
- 기록을 저장할 때 그룹·보기 등 같은 레코드의 다른 namespace를 보존한다.
- 주요 커밋: `de45fff`. 공개 테스트 113개와 최종 release의 관련 PTY 8개를 통과했다.

### M-09. 프로젝트·worktree 그룹, 고정과 접기

- 프로젝트별, worktree별, 그룹 없는 목록을 선택한다. 그룹을 고정·접기·표시명 변경하고 고정 순서를 조정한다.
- 그룹은 보기용 메타데이터다. 이 조작으로 native window, Git branch, worktree 등록이나 agent 실행을 변경하지 않는다.
- 로컬 registry identity와 원격 endpoint fingerprint를 구분한다. 같은 경로 문자열이나 이름이라고 다른 host의 작업을 합치지 않는다.
- 접힌 그룹의 이전 선택을 보관하되 header에서는 agent 명령을 실행하지 않는다. Go To가 일시적으로 대상을 보여줘도 저장한 접기 설정을 바꾸지 않는다.
- 주요 커밋: `4a600ed`. 공개 테스트 114개, 실제 profile 격리·재열기·그룹 조작 흐름과 관련 저장소 검증을 통과했다.

### M-10. terminal별 보기 유지

- filter, 선택 agent, scroll, 정보 밀도를 terminal profile에 저장한다. Auto, Dense, Comfortable을 구분한다.
- 오래된 형식에서 안전하게 읽고, 사용자의 다음 변경부터 versioned namespace에 기록한다. 손상되거나 더 새로운 형식의 데이터를 조용히 덮지 않는다.
- 화면 밖의 선택 agent와 읽고 있던 scroll 위치를 별도로 복원한다. 데이터가 채워지기 전에 빈 화면의 높이로 scroll을 확정하지 않는다.
- 안정적인 profile이 없거나 compact client라면 임시 보기임을 표시한다. 저장 충돌·실패를 알리고 종료 시 저장 대기를 제한한다.
- 주요 커밋: `353b049`. 공개 테스트 119개, UI 224개와 profile·충돌·손상·scroll 관련 실제 PTY 검증을 통과했다.

### M-11. 응답이 필요한 사건으로 이동

- Needs attention 목록, Next/Previous attention, `u`/`U` 순회, `[`/`]` 페이지 이동을 제공한다.
- 승인·질문·차단 요청은 읽어도 provider가 해결하기 전까지 남는다. 단순 idle을 성공으로 보지 않는다. 결과·오류의 읽음 처리와 업무 해결을 구분한다.
- 사건의 store instance, ID, sequence, source, pane, run을 보존한다. 뒤늦은 갱신이 선택한 사건을 다른 사건으로 바꾸지 않는다.
- 이동만으로 읽음 처리하거나 prompt를 보내지 않는다. 연결이 끊긴 원격 사건도 읽을 수 있지만 실행·이동은 현재 identity를 다시 확인한다.
- 오래된 비동기 이동을 취소하고, 이미 제출한 요청의 불명 결과는 자동 반복하지 않는다. 읽음 일괄 처리는 화면을 열 때의 sequence 경계와 store instance를 따른다.
- 주요 커밋: `78cc799`. 공개 테스트 120개, 106개 사건을 다룬 실제 PTY 흐름과 관련 store·UI·native·coordinator 테스트를 통과했다.

### M-12. 작업 위치가 보이는 제목줄

- host와 agent를 먼저 보여주고, 폭이 허용하면 프로젝트·브랜치·cwd를 표시한다. 선택한 agent의 정보 패널에도 같은 형식을 사용한다.
- 사용자가 지정한 pane 제목은 유지한다. 이 기능은 `pane_title`이나 native window 이름을 자동으로 덮어쓰지 않는다.
- 로컬 Git 정보는 최대 128개 cache, 4개 동시 작업, 30초 TTL로 읽는다. Git subprocess는 총 500ms와 출력 16KiB 한도를 사용한다. 원격 cwd는 로컬 파일 경로로 검사하지 않는다.
- 표시할 때 boot, generation, foreground provider/process, managed metadata, cwd를 확인한다. 다른 프로그램으로 바뀌면 이전 agent의 제목을 숨긴다. remote connection 제목은 연결 marker에 묶는다.
- 한글·다중 폭 문자·긴 grapheme를 처리한다. 명령·스타일 문법처럼 생긴 사용자 제목을 실행하거나 제어 영역으로 해석하지 않는다.
- Desk가 없어도 기존 resident가 있으면 브랜치 변경을 갱신한다. 짧게 실행되는 CLI는 새 파일시스템 탐색을 시작하지 않는다. resident도 Desk도 없는 native pane에는 host/provider-or-command/cwd를 표시하며 새 서비스를 띄우지 않는다.
- 주요 커밋: `718c2a5`. 공개 테스트 123개, location 23개, UI 245개, resident 48개, fleet 9개, 실제 PTY 렌더링 검증을 통과했다.

## 4. 기본 흐름은 있지만 완료하지 않은 두 기능

### M-01. 마지막 세션·에이전트 자동 복원 (2026-11-28 완료)

이미 구현한 내용:

- 살아 있는 서버에 대한 마지막 세션 재연결과 cold server 복원을 구분한다.
- 최종 사용자 config를 읽은 뒤 정책을 적용한다. 동시에 여러 client가 시작해도 하나의 startup helper와 복원 계획을 공유한다.
- 명시적 명령, control client, `-f`, layer off, core-only, 사용자 정의 default command의 호환 경계를 유지한다.
- native agent 자리에는 inert pane과 restore slot을 먼저 만들고 durable launch가 그 자리에 재개한다. 일반 shell 명령과 원래의 일회성 provider prompt는 자동 재실행하지 않는다.
- 중복 native 대화 검사, slot·boot·generation 검증, 결과 receipt, 실패 참조 보존을 연결했다. 서버 종료와 명시적 작업 삭제도 구별한다.

중간에 끊긴 배치 복구 (2026-11-28 구현):

- core가 복원 pane을 만들 때 `@masil-restore-binding` tag(`workspace.<digest>.<slot>`)를 붙인다(`new-session`·`new-window`·`split-window`의 `-U`).
- `masil-agent session resume-layout DIGEST BOOT`와 복원 결과 메뉴의 "레이아웃 복원 마저 하기"(`l`)가 tag로 이미 만든 pane을 찾고 빠진 pane만 만든다. startup 잠금과 저장소 잠금을 잡고, 저장본 digest나 서버 boot가 바뀌었으면 거절한다.
- tag 없는 pane이 들어간 창, 순서가 맞지 않는 pane, 여러 session에 흩어진 tag는 건드리지 않는다. 거절한 native slot은 이유(`layout_window_changed` 등)와 함께 보류 행으로 보고하고 참조를 유지한다. 사람이 옮긴 창은 되돌리지 않는다.
- 바인딩 전에 사람이 닫은 pane은 tag로 닫힘을 기록한다. 첫 pane을 닫은 창은 다시 만들지 않는다. 이번 boot에 session의 첫 pane이 닫혔고 tag 있는 pane이 남지 않았으면, 그 pane을 만든 session이 없어졌을 때만 session을 다시 만들지 않는다. session이 사람의 pane만 가진 채 남아 있으면 저장된 창을 `session_changed`로 거절하고 참조를 유지한다.
- launch를 한 번도 받아들이지 않은 slot만 agent를 시작한다. 이미 고정했거나 시작한 slot은 pane·generation·key를 그대로 두므로 결과 불명인 launch에 새 key를 발급하지 않는다.
- 배치 오류가 있으면 `layout_pending`과 자동 저장 중지를 유지하고 `layout_incomplete`로 실패 종료한다. 아니면 `ready`(거절이 있으면 `layout_partial`)로 바꾸고 자동 저장을 다시 켠다.

검증: 생성된 pane 재사용과 관련 없는 입력·현재 창 보존, 바뀐 창, 바인딩 전에 닫은 창과 session, 저장된 첫 pane이 이전 boot에 닫힌 session, 사람의 창만 남은 session, 옮긴 창, agent 등록 중 helper 종료, 배치 오류, startup 대기, 서버 종료 뒤 재시작, provider 부재 뒤 autosave와 두 번째 재시작에서 참조 유지를 test로 확인했다. `make test-ci` 138개 통과.

완료한 남은 조건 (2026-11-28):

1. 실제 PTY 확인: client 두 개를 붙인 상태에서 복원 결과 메뉴를 열고 `l`을 눌렀다. 배치가 완성되고 agent가 재개됐으며, 두 client의 session·window·pane과 다른 session의 미전송 입력은 그대로였다(`test_layout_resume_menu_keeps_every_client_where_it_was`).
2. core 대기열의 닫힘: core가 `#{masil_workspace_closes_pending}`을 제공한다. `resume-layout`은 저장소 잠금을 잡기 전에 대기열이 빌 때까지 최대 10초 기다린다. pane 목록을 읽는 사이에 닫힘이 들어오면 `closes_pending`으로 거절하고 아무것도 만들지 않는다. 기록 helper를 1초 늦춘 상태에서 닫은 창이 다시 생기지 않는 것을 확인했다.
3. 닫은 session과 서버 종료: 복원이 만든 session을 사람이 닫으면, 그 boot에서 만들지 않은 slot은 다음 cold start에서도 만들지 않는다. 그 boot에서 만든 slot은 기존 pane 닫힘 규칙을 따르므로 다른 session으로 옮긴 창은 남는다.

남은 한계: session의 첫 pane이 만들어진 뒤 binding이 기록되기 전에 helper가 죽고 그 session을 닫으면 session id가 없어 3번 규칙이 적용되지 않는다. 그 경우 cold start는 이전처럼 만들지 않은 창을 만든다. 닫힘이 resume 도중에 들어와 거절되면 사용자가 다시 실행해야 한다. 기록 helper가 두 번 실패해 core가 닫힘을 버리면(`@masil-workspace-close-error`) 대기열은 빈 것으로 보이므로, 그 창은 resume에서 다시 생긴다. 이전 core로 시작한 서버는 대기 상태를 알려 주지 않으므로 기다리지 않는다.

주요 코드: [startup.rs](/Users/ochi/Documents/Projects/masil/agent/src/session/startup.rs), [recovery.rs](/Users/ochi/Documents/Projects/masil/agent/src/session/recovery.rs), [session.rs](/Users/ochi/Documents/Projects/masil/agent/src/session.rs), [managed/store.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/store.rs), [operations.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/operations.rs).

### M-02. 수동 저장 없이 최근 작업 자동 저장 (2026-11-28 완료)

이미 구현한 내용:

- 최초 수동 저장 없이 변경된 workspace를 기본 5초 주기로 저장한다. 명시적인 기존 autosave interval도 지원한다.
- 실행 중인 saver도 자동 저장 정책을 다시 읽는다. 저장을 꺼도 그 loop의 다른 coordinator 역할은 유지한다.
- 저장본을 machine/user/canonical socket으로 구분한다. 원자적 쓰기, boot·teardown·close fence, 자동 보관 한도, 미해결 참조 보호를 적용한다.
- 명시적으로 닫은 pane/window/session/link와 정상 shutdown을 구별한다. 이동한 작업을 옛 위치의 삭제 기록 때문에 없애지 않는다.

재개 후 확인한 원인: pane이 64개를 넘으면 일부 참조가 빠진 것이 아니라 snapshot 수집 전체가 실패했다. 실패는 사용자에게 보이지 않았고, 그 서버에서는 자동 저장이 한 번도 일어나지 않았다.

완료한 내용:

1. snapshot은 화면·판정용 목록과 별도로, 서버당 4096 pane까지 한 번의 목록에서 native 식별 정보만 읽는다. 화면 캡처와 쓰기는 없다. 더 큰 서버는 일부만 저장하지 않고 거부한다.
2. agent 관리 한도 64는 agent pane만 센다. shell과 agent가 아닌 pane은 세지 않는다. 목록 출력 한도는 4 MiB이고, 다른 native 명령은 256 KiB를 유지한다.
3. 수집 전후의 session·window·link·pane·PTY generation 구조와 live native 참조의 boot·generation·foreground pgid를 비교한다. 바뀌었으면 저장하지 않고 다음 5초 확인에서 다시 시도한다. 실패한 복원의 보존 참조는 비교에서 제외하고 유지한다.
4. 자동 저장 실패는 `@masil-workspace-save-error`, `session policy`의 `save_error`, 저장본 메뉴의 비활성 행에 표시한다. 연속 경합은 세 번째부터 표시하고, 다음 성공 저장이 지운다.
5. agent 2개와 shell 66개 이상, linked window가 있는 서버에서 두 native 참조를 저장하고, cold restart 뒤 두 agent가 재개되는 것을 검증했다.

남은 한계: agent가 64개를 넘는 서버도 snapshot은 모든 참조를 저장하지만, 관리 기능은 `too_many_agents`로 거부한다. 그런 서버에서 64개를 넘는 agent를 복원하는 흐름은 검증하지 않았다.

주요 코드: [session.rs](/Users/ochi/Documents/Projects/masil/agent/src/session.rs), [managed/mod.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/mod.rs), [native_ui.rs](/Users/ochi/Documents/Projects/masil/agent/src/native_ui.rs), [layout.rs](/Users/ochi/Documents/Projects/masil/agent/src/layout.rs).

## 5. 다음 기능이 반드시 유지해야 할 계약

- C core는 PTY와 원래 provider TUI를 계속 담당한다. Rust의 관리 기능을 위해 provider 입력창을 대신 구현하거나 native TUI의 미전송 입력을 수집하지 않는다.
- pane 숫자, agent 이름, cwd만으로 동일 작업을 판정하지 않는다. endpoint/server identity와 boot/run/generation을 행동 직전까지 유지한다.
- window 이동에서는 stable link identity도 필요하다. 같은 pane이 여러 연결에 속할 수 있다.
- 작업 요청, process 시작, provider의 대화 보고, 입력 전달, 실제 작업 완료는 다른 상태다. 하나를 다른 단계의 성공 증거로 쓰지 않는다.
- timeout·통신 단절 뒤 결과가 불명이라면 기존 receipt를 확인한다. 새 operation으로 start/send를 반복하지 않는다.
- native conversation 실행 책임은 durable managed launch에 모은다. 배치 복원과 agent 복원을 각각 실행해 pane이나 대화를 중복 생성하지 않는다.
- 명시적 종료 기록은 다음 복원에서 제외한다. shutdown·hibernate·단순 연결 해제는 영구 삭제가 아니다.
- 부분 실패한 native 참조와 그 원본 저장본은 성공 또는 명시적 포기 전까지 보존한다.
- 개인 UI 상태는 안정적인 profile과 revision으로 격리한다. 다른 namespace, 손상 데이터, 새 형식의 상태를 임의로 덮지 않는다.
- 원격 cache는 마지막 관측 표시용이다. mutation 전에 현재 host와 대상 identity를 확인한다. 원격 경로를 로컬 파일로 해석하지 않는다.
- 초안·큐·template prompt·음성 전사는 자동 전송하지 않는다. agent idle만으로 후속 작업을 자동 실행하지 않는다.
- 기존 approval, sandbox, semantic circuit breaker 기본값을 편의 기능에 끼워 변경하지 않는다. 음성·휴면·OS 입력기 강제 전환은 기본 OFF 계약을 유지한다.

완료 기능과 후속 기능의 범위가 겹칠 때는 기존 구현을 재사용한다.

- M-10에서 개인별 밀도와 보기 저장을 완료했다. M-40에서는 이를 다시 만들지 않고 자동 theme, 접근성, 모바일 표시와 연결한다.
- M-11에서 incident별 attention과 조건부 읽음을 완료했다. M-20의 추가 범위는 개인 재확인 표시와 provider 해결 상태의 분리다.
- M-07에 host 범위와 endpoint를 이용한 탐색이 있다. M-35의 남은 범위는 저장 host 목록과 추가·이름 변경·삭제의 일관된 사용자 흐름이다.
- M-09의 worktree 그룹은 탐색·표시 기능이다. M-27–M-29의 생성·채택·setup·삭제 동작을 완료한 것은 아니다.
- M-06의 대화 재개는 M-44 휴면의 기반일 뿐이다. 현재 실행을 중단해도 되는지 판정하는 조건과 racing input 검사는 별도로 구현해야 한다.

## 6. M-13 착수 전 조사 결과

다음 내용은 코드 조사 결과다. 수정 완료 보고가 아니다. M-13을 시작할 때 현재 코드와 다시 대조하고, 아래 미확정 설계를 먼저 정해야 한다.

### 6.1 TUI 초안 저장 위치와 소유권

- 현재 Masil draft/prompt dialog는 메모리의 입력 필드를 사용한다. 화면 취소·전송·대상 변경·재시작 후에도 남는 자동 보존 기능은 아직 없다.
- `Manager::draft`는 tmux의 draft buffer에 복사하는 동작이다. provider 전송 receipt가 아니므로 이를 근거로 영속 초안을 지우면 안 된다.
- 기존 operation store를 확장하고 client profile, endpoint identity, draft 자체 ID, revision, bound run을 명시하는 안이 적합하다. 기존 queue row나 view_preferences를 초안 저장소처럼 재해석하지 않는다.
- 재시작 전후 모든 agent를 식별하는 일반적인 stable logical ID는 확정되지 않았다. 이름·pane·cwd로 새 run에 자동 연결하지 않는다. 이전 run의 초안은 held 상태로 보여주고 사용자가 명시적으로 복사·선택하는 보수적 설계를 우선 검토한다.
- 정확한 schema, 보관 한도, 보존 기간, held 초안 UI와 logical identity 연결 규칙은 아직 결정하지 않았다.
- 2026-11-28 2단계 구현(미커밋, 호출하는 곳 없음): [composer_drafts.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/composer_drafts.rs)와 operation store의 `composer_drafts` feature table로 다음을 정했다.
  - 소유: TUI가 쓰는 로컬 store에 client profile별로 둔다. 원격 endpoint agent의 초안도 같은 로컬 store에 `endpoint_key`로 구분해 둔다. 한 profile은 `(endpoint_key, run)`마다 초안 하나를 가진다. 초안 ID는 store가 만든 nonce다. profile이 `unstable`이면 저장하지 않고 `client_profile_unstable`을 돌려준다.
  - bound/held: 저장한 endpoint_key·pane·boot·generation·run 다섯 값이 현재 목록의 agent와 모두 같을 때만 bound다. 이름·cwd·provider는 비교하지 않는다. held 상태는 저장하지 않고 목록과 비교해 정한다. held 초안은 `adopt`로만 새 run에 옮기며, 대상 run에 다른 초안이 있으면 거부한다.
  - revision: 모든 save·discard·adopt는 composer가 읽은 `(id, revision)`을 CAS로 확인한다. 어긋나면 `draft_conflict`를 돌려주고 아무것도 바꾸지 않는다. 같은 run에 base 없이 두 번째 초안을 만들려 해도 `draft_conflict`다. 내용이 빈 composer를 저장하면 초안을 지운다. 이미 사라진 초안을 비우는 저장은 성공(`Cleared`)이고, 이미 사라진 초안의 discard도 성공이다.
  - 보존: 기간으로 지우지 않는다. 본문은 보내거나 비우거나 discard할 때까지 남는다(queue의 D8과 같다). 한도는 본문 128 KiB, 첨부 경로 16개(각 4096 byte), profile당 64개·2 MiB, store 전체 256개·8 MiB다. 한도를 넘는 저장은 `draft_quota`로 거부하고 기존 초안을 밀어내지 않는다.
  - 실패와 miss: `load`는 store 파일이나 table이 없을 때만 빈 목록이다. server socket이 없거나 store를 읽지 못하면 `store_unavailable` 오류다. 행 하나의 column 타입·UTF-8·revision·첨부 JSON이 잘못되면 그 행만 `damaged`로 따로 보고한다. save·adopt는 손상 행을 `draft_damaged`로 거부해 덮어쓰지 않고, discard는 허용한다. 알려진 한계: 외부에서 id를 텍스트가 아닌 값으로 바꾼 행은 id로 discard할 수 없다. Masil은 이런 행을 쓰지 않는다.
  - 2026-11-29 추가: 마지막 전송 결과를 모르는 초안은 `send_unknown` column에 operation key(없으면 빈 문자열)를 남긴다. 텍스트가 아니므로 revision을 올리지 않고, 그 사이 글을 고쳤어도 id로 기록한다. TUI는 보내기 직전에 빈 표시를 먼저 쓰므로, 전송 도중 desk가 끝나거나 죽어도 다음 시작에 경고가 남는다. 전달 확인이면 초안을 지우고(더 새 revision이 남으면 표시만 지운다), 미전달 확인이면 표시를 지운다. 다른 run으로 adopt해도 표시는 유지한다. 이전 run이 이미 받았을 수 있기 때문이다.
  - 2026-11-29 3·4단계 구현(미커밋): [ui/composer_draft.rs](/Users/ochi/Documents/Projects/masil/agent/src/ui/composer_draft.rs)와 [ui/managed.rs](/Users/ochi/Documents/Projects/masil/agent/src/ui/managed.rs)에서 다음을 연결했다.
    - TUI의 프롬프트 전송 dialog와 초안 준비(tmux buffer) dialog는 같은 run의 초안 하나를 공유한다. 각 dialog는 열 때 읽은 `(id, revision)`을 Book에 등록하고, 저장은 desk의 최신 사본이 아니라 그 revision으로 CAS를 건다. 그래서 같은 desk의 두 dialog도 서로 덮어쓰지 않는다. 열 때 저장된 글을 채우고, 마지막 입력 0.7초 뒤(desk의 1초 poll 주기에 맞춰 늦으면 2초 안팎), Esc로 닫을 때, agent가 목록에서 빠져 dialog가 닫힐 때, desk가 끝날 때(최대 3초 대기) 저장한다. 저장소 호출은 blocking thread에서 하나씩 돌고, 요청 순서 번호보다 오래된 저장은 쓰지 않는다.
    - 프롬프트 전송은 보낼 글을 먼저 저장하고, receipt가 `delivered`·`native_accepted`·`user_confirmed_delivered`일 때만 그 revision으로 지운다. `not_delivered`나 일반 실패는 초안을 남긴다. 결과 불명은 초안을 남기고 `send_unknown`을 기록하며, 다음에 열면 note에 `agent operation resolve KEY` 안내를 보인다. 자동 재전송은 없다. buffer 복사는 전송이 아니므로 초안을 남긴다.
    - 다른 입력창이 바꾼 초안에 저장하려 하면(`draft_conflict`) 이 dialog는 더 저장하지 않고 note에 이를 알린다. Enter는 이 글을 쓰고 Esc는 닫으며 다른 초안을 남긴다. 저장 실패는 dialog notice나 toast로 보이고, 실패한 글은 다음 입력이나 닫을 때 다시 저장한다(실패 직후 반복 재시도는 하지 않는다). 충돌 상태 dialog가 agent 이탈로 닫히면 글을 남기지 못했다고 toast로 알린다. desk 종료 때는 알릴 화면이 없다. 고정 client profile이 없는 터미널은 note에 MASIL_CLIENT_KEY 안내를 보이고 저장하지 않는다.
    - held 초안은 명령 팔레트의 "보류 초안 쓰기"(선택한 agent로 adopt 후 전송 dialog 열기)와 "보류 초안 지우기"(확인 dialog)로만 다룬다. 읽을 수 없는 행은 "읽을 수 없는 초안 지우기"로 지운다. 플러그인 명령이 채운 글은 같은 run에 저장된 초안이 있으면 저장하지 않는다.
    - 1단계 보정: literal 명령의 실패 코드는 `failure::classify`의 unknown 분류 전체(`wait_timeout`, `api_timeout` 등)를 `outcome_unknown`으로 돌려준다.
    - 검증: `cargo test --locked --manifest-path agent/Cargo.toml` 1079개 통과(UI 초안 테스트 7개 포함), `test_managed_agents` 27개 통과(1개 skip). 적대적 리뷰 지적 9건 중 8건을 반영했다. 로컬 clippy 1.96은 이번 hunk 밖의 기존 코드에서 30건을 보고한다.
    - 남은 한계: `send-keys --run`은 run만 비교하고 boot·generation은 비교하지 않는다. run ID가 boot를 넘어 유일한지는 확인하지 않았다.
  - 2026-11-29 5단계 구현(미커밋): [mobile/src/drafts](/Users/ochi/Documents/Projects/masil/mobile/src/drafts)에서 모바일 초안을 연결했다.
    - 저장: 모바일 전용 Expo SQLite 파일 `masil-drafts.db`의 `composer_drafts` table이다. TUI store와 동기화하지 않는다. 소유자는 host·server socket·pane(pane_id 우선)·run 네 값이고, 모두 같은 목록 agent에만 bound다. run이 없는 pane은 저장하지 않고 note로 알린다. CAS, 빈 저장의 삭제, 한도(본문 128 KiB, 첨부 4096 byte, host당 64개·2 MiB, 전체 256개·8 MiB), 손상 행 분리 보고, `store_unavailable`과 빈 목록의 구별은 TUI 규칙과 같다. 기간 만료는 없다.
    - composer: `MobileComposer`는 run별로 key를 받아 다시 mount된다. 한 run의 세션은 앱 안에서 하나이며, 화면을 떠나도 저장과 전송 receipt가 끝날 때까지 남는다. 그래서 전송 중 terminal tab으로 갔다 돌아와도 같은 revision을 이어 쓴다. 마지막 입력 0.7초 뒤, 앱이 background로 갈 때, composer가 사라질 때 저장한다. 첨부 경로는 전역 store가 아니라 그 run의 초안에 속한다.
    - 전송: 보내기 직전 저장하고 빈 unknown 표시를 남긴다. 보낼 글은 그 시점의 초안에서 만든다. `delivered`·`native_accepted`·`user_confirmed_delivered`와 literal 명령의 `keys_delivered`만 그 revision을 지운다. 전송 중 새로 쓴 글은 남는다. 요청이 휴대폰을 떠나지 않은 경우만 미전달이다. RPC timeout, 연결 끊김, host stderr의 `error[CODE]`나 `store_unavailable: CODE:`가 unknown 분류인 경우, 실패 exit로 출력된 receipt JSON의 미확정 stage는 결과 불명으로 보고 operation key를 남긴다. 결과 불명 표시가 있으면 보내기·대기열 추가 전에 확인 dialog를 띄운다. 확인한 재전송이 미전달이면 이전 표시를 되살린다. 대기열 추가 성공도 초안을 지운다. 대기열 추가에는 operation key가 없어 timeout이면 빈 표시만 남는다.
    - 늦은 결과: 음성 transcript(host·OS), 플러그인 결과의 draft, 마크업 prefill, 파일 첨부는 시작할 때의 run으로 간다. 그 run의 composer가 열려 있으면 그 composer에, 아니면 저장된 초안에 붙인다. 넣지 못하면 오류로 알린다. 플러그인 slash 명령이 돌려준 글은 명령 글을 정리한 뒤 채운다. 마크업 모달의 자체 음성 입력칸은 mount된 동안만 받는다.
    - held: 목록에 없는 run의 초안 수를 composer chip으로 보이고, sheet에서 "여기로 가져오기"(이 run에 글이 없을 때만)와 확인 후 지우기를 제공한다. 읽을 수 없는 행도 같은 sheet에서 지운다.
    - 검증: `mobile`에서 `npm run typecheck` 통과, `npx vitest run` 85개 통과(1개 skip, 초안 테스트 33개). 적대적 리뷰 지적 7건과 재확인에서 나온 2건(나가 있는 전송이 세션을 붙잡지 않음, 화면에 없는 세션의 저장 실패를 성공으로 보고)을 반영했다.
    - 남은 한계: 실제 기기나 simulator에서 확인하지 않았다. 다른 휴대폰이나 TUI와 초안을 동기화하지 않는다. AgentRow에 boot·generation이 없어 run만 비교한다. 연결이 끊긴 host의 agent 목록이 오래되면 실행 중인 다른 agent의 초안도 held로 보일 수 있다.
  - 2026-11-29 6단계 완료 확인: 재시작, 저장 실패, 충돌, run 교체, 결과 불명 다섯 경우를 TUI와 Android emulator에서 확인했다.
    - TUI: 로컬 전용 PTY 테스트 `tests/test_composer_drafts.py` 6개가 3회 연속 통과했다. desk를 끝내고 다시 열면 글이 남고 전송·초안 준비 dialog가 같은 글을 본다. store 파일을 읽기 전용으로 바꾸면 "Draft not saved"가 보이고 권한을 되돌린 다음 입력이 저장된다. 두 desk가 같은 초안을 열면 나중에 쓴 쪽에 충돌 안내가 보이고 먼저 저장한 글이 남는다. run을 바꾸면 새 run의 dialog는 비어 있고 팔레트의 "Use held draft of"로만 옮겨진다. "Discard held draft of"는 확인 뒤에만 지운다. 결과 불명은 store 행의 `send_unknown`을 직접 넣어 만들었고, 다시 열면 `agent operation resolve` 안내가 보이며 agent 입력은 늘지 않는다. `tests/`는 `.gitignore` 규칙상 로컬 전용이고 이 테스트는 추적하지 않는 `test_managed_ui.py`에 기대므로 커밋하지 않았다.
    - 모바일: 격리한 masil server·relay·`remote daemon`과 가짜 codex agent에 release APK를 pairing해 확인했다. 앱을 강제 종료한 뒤 다시 열어도 글이 남았다. 열린 composer 아래에서 DB 행의 revision을 올리면 다음 저장에서 충돌 안내가 보이고 행은 바뀌지 않았다. DB 파일을 읽기 전용으로 바꾸고 앱을 열면 저장 실패가 보였다. daemon을 SIGSTOP한 채 보내면 60초 뒤 결과 불명 안내가 보였고, daemon을 재개하자 밀린 요청이 실제로 agent에 도착했다(`INPUTS:1`). 다시 보내기는 확인 dialog를 띄웠고, 취소하고 앱을 재시작해도 경고가 남았으며 agent 입력은 1회였다. agent를 닫고 다시 시작하면 composer가 비고 보류 초안 chip이 보였다. "여기로 가져오기"는 행을 새 pane·run으로 옮기고 결과 불명 표시를 유지했다. 확인한 재전송이 전달되자 행이 지워졌다. 보류 초안 "지우기"는 확인 뒤에만 지웠다.
    - 확인 중 고친 것: 보류 초안 sheet의 버튼이 Android navigation bar에 가려졌다. `AgentOptionsSheet`처럼 하단 safe-area inset을 padding에 더해 고쳤고 emulator에서 다시 확인했다. literal 명령의 `literal_error_code`는 CLI stderr의 `masil-agent: error[CODE]: ` 접두 때문에 unknown 분류를 놓쳐 `prompt_failed`를 돌려줬다. 접두를 떼고 분류하도록 고쳤다(모바일은 이미 `error[CODE]`를 읽으므로 동작은 같았다).
    - 남은 한계: iOS는 확인하지 않았다(이 환경에서 simulator에 입력을 보낼 도구가 없다). 모바일 저장 실패 안내는 native 오류 문장을 그대로 보인다. 읽기 전용 상태에서 열린 DB 연결은 권한이 돌아와도 앱을 다시 열 때까지 저장하지 못한다. TUI 결과 불명은 실제 전송 경로가 아니라 저장 행으로 만들었다. 6.1의 기존 한계(run만 비교, 기기간 동기화 없음, 오래된 목록의 held 표시)는 그대로다.

### 6.2 모바일 초안과 첨부

- [MobileComposer.tsx](/Users/ochi/Documents/Projects/masil/mobile/src/components/MobileComposer.tsx)는 본문을 local state에, 첨부 경로를 전역 composer state에 둔다. host/agent 전환과 늦게 끝나는 전송·음성 결과가 다른 초안에 적용되지 않도록 owner와 revision을 전달해야 한다.
- 현재 성공한 Promise 뒤에 본문·첨부를 비우는 경로가 있다. 구체적인 전달 receipt를 확인하고, 전송을 시작할 때의 revision만 지워야 한다. 전송 중 새로 쓴 문장은 남겨야 한다.
- [replica-db.ts](/Users/ochi/Documents/Projects/masil/mobile/src/storage/replica-db.ts)는 Expo SQLite에 agent/timeline cache를 보관한다. 이 cache API는 오류를 무시하므로 초안 영속성 API로 그대로 쓰면 저장 실패를 숨긴다.
- 모바일 전용 draft table을 추가하는 안은 검토 대상이다. TUI 저장소와 모바일 로컬 저장소를 쓴다는 사실만으로 기기간 자동 동기화가 되는 것은 아니다. 동기화 범위와 충돌 정책은 별도 결정해야 한다.
- 일반 composer의 첨부는 대상 host의 파일 경로를 본문에 포함하는 방식이다. 임의의 로컬 파일 업로드로 해석하지 않는다. 별도 markup 이미지 흐름의 임시 asset 만료와 파일 bytes 보존은 M-16과 함께 다뤄야 한다.

### 6.3 전송 결과 불명과 literal control 경로

[remote/rpc.rs](/Users/ochi/Documents/Projects/masil/agent/src/remote/rpc.rs)의 `agent.prompt.request`에서 다음 경계를 확인했다.

1. 일반 prompt 요청 실패 시 `force_keys`가 켜져 있으면 raw key 전송으로 다시 시도하는 경로가 있다. 이미 전달됐는지 불명인 경우에도 다른 경로로 다시 보낼 수 있으므로, 결과 불명 상태의 자동 fallback을 제거해야 한다.
2. `/` 또는 `!`로 시작하는 명령은 별도의 raw text+Enter 경로로 들어간다. 이 경로에도 caller가 선택한 run과 현재 boot/generation을 전달하고 검증해야 한다.
3. 기존 `Manager::keys`와 endpoint의 expected identity 검사가 재사용 지점이다. 현재 local `send-keys` CLI를 호출하는 것만으로는 모바일 caller의 과거 run을 검증하지 못한다.
   - 2026-11-28 1단계 구현(미커밋): 1번 fallback을 제거했다. 2번 literal 경로는 `send-keys TARGET --run RUN TEXT` 뒤 첫 receipt의 pane·run으로 `Enter`를 보내 `Manager::keys`의 identity guard를 거친다. 새 제약은 한 줄, 64자 이하다(core literal key 한도). 실패 코드는 `prompt_failed`, `outcome_unknown`(text 전달 불명), `literal_partial`(text 입력 후 Enter 불명)로 나눈다. 모바일은 아직 모든 오류에서 초안을 남기므로 `literal_partial`·`outcome_unknown` 뒤 재전송 안내는 후속 작업이다.
4. `keys_delivered`는 키 전달 결과다. provider가 prompt를 수락하거나 작업을 완료했다는 의미로 바꾸지 않는다.
5. queue 추가는 기존 전송 receipt와 같은 수준의 idempotent operation 계약이 아니다. enqueue timeout에서 초안을 지우거나 자동 enqueue를 반복하기 전에 추가 결과를 식별할 계약이 필요하다.

### 6.4 M-13에서 권장하는 작은 구현 단위

1. 원격 전송 fallback과 literal control의 identity·불명 결과 경계를 먼저 보정하고 회귀 테스트를 추가한다.
2. 초안 owner/schema/revision과 save/load/conflict/held 상태를 정한다. 저장 실패는 cache miss와 구별한다. (2026-11-28 구현, 미커밋. 6.1 참고)
3. TUI 자동 저장·재열기와 buffer 복사를 연결한다. provider TUI 입력은 읽지 않는다. (2026-11-29 구현, 미커밋. 6.1 참고)
4. enqueue/send receipt와 초안 삭제를 연결한다. 늦은 응답이 더 최신 revision을 지우지 않게 한다. (2026-11-29 TUI 전송 receipt 구현, 미커밋. TUI에는 글을 enqueue하는 입력창이 없어 enqueue 연결은 M-14와 함께 한다.)
5. 모바일 저장, host 전환, offline 재시작, 첨부 owner, 늦은 음성 결과를 연결한다. (2026-11-29 구현, 미커밋. 6.1 참고)
6. 재시작·저장 실패·다른 client 충돌·run 교체·unknown delivery fixture를 통과한 뒤 기능을 완료 처리한다. (2026-11-29 TUI PTY와 Android emulator에서 확인하고 완료 처리. 6.1 참고)

주요 파일: [ui/managed.rs](/Users/ochi/Documents/Projects/masil/agent/src/ui/managed.rs), [operations.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/operations.rs), [managed/prompt.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/prompt.rs), [managed/queue.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/queue.rs), [AgentDetailScreen.tsx](/Users/ochi/Documents/Projects/masil/mobile/src/screens/AgentDetailScreen.tsx).

## 7. M-13부터 M-44까지 남은 기능별 작업

아래는 원래 승인한 기능 카드의 사용자 결과, 실행 단계, 완료 조건을 정리한 목록이다. 모두 아직 미완료다. “현재 기반”은 원래 계획에서 조사한 재사용 후보이며, 기반 존재만으로 해당 기능을 완료 처리하지 않는다. 파일 링크는 현재 존재 여부를 확인했지만, 실제 수정 범위는 착수 시 다시 정해야 한다.

### M-13. 작성 중 프롬프트 자동 보존 (2026-11-29 완료, 6.1 참고)

사용자 결과: 다른 pane으로 이동하거나 Masil을 다시 열어도 작성 중 문장과 첨부가 남는다.

재사용 기반: draft와 영속 prompt queue 기반 있음. 모든 입력창의 자동 초안 저장은 별도 점검 필요.

해야 할 구현:

1. 보내기 전 초안을 logical owner와 revision으로 저장한다
2. native TUI 입력칸을 긁어 저장하지 않고 Masil 소유 composer에만 적용한다
3. enqueue/send receipt와 초안 삭제를 연결하고 재시작 후 자동 입력 없이 복원한다

완료를 확인할 조건:

- 종료·화면 전환 후 초안이 남는다
- 전송 결과 모름이면 같은 초안을 다시 자동 전송하지 않는다
- 저장 실패·다른 client 수정 충돌을 표시한다

검토할 기존 파일: [agent/src/ui/managed.rs](/Users/ochi/Documents/Projects/masil/agent/src/ui/managed.rs), [agent/src/ui/queue.rs](/Users/ochi/Documents/Projects/masil/agent/src/ui/queue.rs), [agent/src/managed/operations.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/operations.rs), [mobile/src/components/MobileComposer.tsx](/Users/ochi/Documents/Projects/masil/mobile/src/components/MobileComposer.tsx).

원래 계획의 추가 파일 후보: `agent/src/managed/composer_drafts.rs`, `tests/test_composer_drafts.py`. 생성 여부와 이름은 착수 시 정한다.

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-14. 편집 가능한 후속 프롬프트 대기열 (2026-11-29 완료)

사용자 결과: 바쁜 에이전트에게 줄 다음 지시를 쌓고 수정·순서 변경·삭제한다.

재사용 기반: 영속 큐·revision 검사·수동 전송·원격 endpoint 큐 경로 있음.

해야 할 구현:

1. 기존 queue edit/move/remove/attachment와 receipt 상태를 공통 UI model로 묶는다
2. stale revision conflict를 해결 행동으로 연결한다
3. 이전 run의 큐를 held로 유지하고 새 run으로 명시적 복사하게 한다

완료를 확인할 조건:

- 같은 operation 재시도가 한 번만 전달된다
- 이전 run의 대기 항목이 재개된 agent에 자동으로 보내지지 않는다
- endpoint 큐와 로컬 큐가 같은 상태 의미를 쓴다

검토할 기존 파일: [agent/src/managed/queue.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/queue.rs), [agent/src/managed/operations.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/operations.rs), [agent/src/ui/queue.rs](/Users/ochi/Documents/Projects/masil/agent/src/ui/queue.rs), [mobile/src/components/MobileComposer.tsx](/Users/ochi/Documents/Projects/masil/mobile/src/components/MobileComposer.tsx).

활성화 계약: 기존 기능 유지 후 단계별 활성화.

2026-11-29 구현과 확인(규칙은 [docs/prompt-queue.md](/Users/ochi/Documents/Projects/masil/docs/prompt-queue.md)):

- 공통 model: `managed::queue::actions(state, held, has_body)`가 항목마다 허용하는 동작을 정한다. CLI·endpoint 목록은 이를 `actions`로 내보내고, TUI 키와 모바일 버튼이 같은 표를 쓴다. 이전 run 항목은 상태와 관계없이 지우기와 복사(본문이 있을 때)만 허용한다. `show`도 대상 agent의 지금 run과 비교해 `held`를 보인다.
- 원격 RPC: `agent.queue.{show,edit,move,copy}.request`를 더했고, send·remove는 `revision`을 받는다. 인자는 `queue_rpc_args`가 만들며 `-`로 시작하는 target, 음수 id, 옵션 이름과 같은 본문을 거절한다. `host.info`의 `capabilities.queue_editing`이 이를 알린다.
- 모바일: 화면 아래의 대기열 막대가 sheet를 연다. sheet는 이 run 항목과 이전 run 항목을 나눠 보이고 `actions`에 있는 버튼만 보인다. 보내기·전송 확인·지우기는 확인 창을 거친다. 목록은 화면을 열 때, 호스트가 연결될 때, run이 바뀔 때 다시 읽는다. 이전 화면은 화면을 연 순간에 연결돼 있지 않으면 목록을 끝내 읽지 않았다.
- 충돌 해결: 고치기가 `queue_stale`·`queue_held`·`queue_not_staged`·`queue_sending`으로 거절되면 TUI는 그 글을 새 prompt 편집기로 다시 열고, 모바일 편집기는 "새로 저장"으로 바뀐다. 다른 거절은 다음에 할 일(복사, 기다림, 다시 누르기)을 함께 보인다.
- M-13 연결: TUI prompt 창의 Ctrl-Q(또는 "대기열 ^Q" 버튼)가 글을 보내지 않고 대기열에 넣는다. 넣기 전에 초안을 저장하고 결과 모름 표시를 붙이며, 성공하면 지우고 거절되면 표시만 뗀다. 창을 연 뒤 run이 바뀌었으면 `queue_held`로 거절한다.
- 검증: `cargo test` 1088개 통과, clippy 경고 0, 모바일 `tsc --noEmit` 통과, `vitest` 97개 통과(1개 skip). 로컬 전용 `tests/test_queue.py` 7개, `test_remote_parity.py` 8개(1개 skip), `test_composer_drafts.py` 6개 통과. 적대적 리뷰 지적 5건 중 4건과 Ctrl-Q 지적의 일부(넣기 전 결과 모름 표시)를 반영했고 재확인에서 회귀가 없었다.
- Android emulator: 격리한 server·relay·`remote daemon`과 가짜 codex agent에 release APK를 pairing해 확인했다.
  - 옮기기와 고치기가 host 저장소에 반영됐다.
  - 편집기를 연 채 desk에서 같은 항목을 고치면 저장이 거절되고 "새로 저장"으로 바뀌었다. 새로 저장한 글은 새 항목으로 들어갔고 desk의 글이 남았다.
  - daemon을 SIGSTOP한 채 보내면 60초 뒤 결과 모름 안내가 보였다. 같은 항목을 다시 보낸 뒤 daemon을 재개하자 agent 입력은 1회였다(`INPUTS:1`). 두 번째 요청은 앱이 연결 끊김으로 막았다. 이어서 host에서 같은 항목을 이전 revision과 revision 없이 다시 보내도 `queue_not_staged`로 거절되고 입력은 그대로 1회였다.
  - 같은 pane의 이전 run 항목(저장소 행의 run을 바꿔 만듦)은 "이전 run" 칸에 복사·지우기만 보였다. host에서 보내기는 `queue_held`로 거절됐고 새 run의 agent 입력은 0회였다. 복사는 이 run에 새 항목을 만들었고, 지우기는 확인 뒤에만 지웠다.
- 남은 한계:
  - `queue add`에는 operation key가 없다. 답을 받지 못한 add를 다시 하면 두 번 들어갈 수 있다.
  - agent를 닫고 새 pane에서 다시 시작하면 이전 항목은 `queue --held`에만 남는다. 모바일에는 이 목록을 여는 RPC가 없다.
  - 모바일의 첨부 붙이기·떼기 편집은 M-16 범위로 남겼다.
  - 대기열 행과 AgentRow에 boot·generation이 없어 run만 비교한다.
  - TUI에서 Ctrl-Q가 거절될 때 dialog에 초안 연결이 없으면(초안 꺼짐, 플러그인이 채운 글) 글이 남지 않는다. Enter 전송도 같다.
  - endpoint agent가 다시 시작된 뒤의 Ctrl-Q는 `queue_held`가 아니라 `identity_mismatch`로 거절된다. 초안은 남는다.
  - 결과 모름으로 표시된 queue 초안의 TUI note는 "보내기" 기준 문장을 쓴다.
  - `failure.rs`의 `queue_remote_unsupported`는 더 이상 내보내지 않는다.
  - 모바일 `outcomeOfReceipt`는 `rejected_before_effect` 같은 미전달 stage도 결과 모름으로 본다. 안전한 쪽의 오판이며 queue send에서 그런 receipt가 나오는 경로는 찾지 못했다.
  - iOS는 확인하지 않았다.

### M-15. 자주 쓰는 지시·명령 프리셋

사용자 결과: 검토·테스트·설명 요청과 자주 쓰는 terminal 명령을 프로젝트별로 재사용한다.

재사용 기반: layout의 command·agent·queue 초안 기반 있음.

해야 할 구현:

1. 전역/프로젝트 prompt preset과 shell argv preset을 구분한다
2. 입력값 치환은 명시적 필드만 허용하고 shell eval을 하지 않는다
3. prompt preset은 composer/queue에 먼저 채운다

완료를 확인할 조건:

- 선택만으로 agent prompt나 shell command가 실행되지 않는다
- 프로젝트 preset 변경 후 신뢰가 필요한 실행 명령은 재확인한다
- env·secret 값은 preset에 자동 복사하지 않는다

검토할 기존 파일: [agent/src/layout.rs](/Users/ochi/Documents/Projects/masil/agent/src/layout.rs), [agent/src/managed/commands.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/commands.rs), [agent/src/ui/palette.rs](/Users/ochi/Documents/Projects/masil/agent/src/ui/palette.rs).

원래 계획의 추가 파일 후보: `agent/src/managed/presets.rs`, `tests/test_agent_presets.py`. 생성 여부와 이름은 착수 시 정한다.

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-16. 파일·이미지 첨부와 원격 경로 처리

사용자 결과: 드롭·붙여넣기로 파일을 붙이고 대상 호스트에서 읽을 수 있는 경로를 확인한다.

재사용 기반: queue 경로 첨부·원격 절대경로 검사 기반 있음.

해야 할 구현:

1. 기존 file transfer capability를 사용해 대상 host에 stage한다
2. terminal이 주는 파일 경로와 local OS image clipboard 경로를 구분한다
3. 전송 완료 후에만 첨부를 ready로 하고 전송 취소·임시 파일 retention을 정한다

완료를 확인할 조건:

- SSH 안의 서버가 client 로컬 경로를 자기 파일로 해석하지 않는다
- upload 중 끊기면 전송 완료된 첨부처럼 보내지 않는다
- 제한 초과·symlink 변경·삭제된 첨부를 전송 직전에 거절한다

검토할 기존 파일: [agent/src/managed/transfer.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/transfer.rs), [agent/src/remote/files.rs](/Users/ochi/Documents/Projects/masil/agent/src/remote/files.rs), [agent/src/managed/queue.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/queue.rs), [agent/src/ui/queue.rs](/Users/ochi/Documents/Projects/masil/agent/src/ui/queue.rs), [mobile/src/components/MobileComposer.tsx](/Users/ochi/Documents/Projects/masil/mobile/src/components/MobileComposer.tsx).

원래 계획의 추가 파일 후보: `agent/src/ui/attachment_picker.rs`. 생성 여부와 이름은 착수 시 정한다.

활성화 계약: 지원 capability에서만 노출. 원격 전송·마이크 권한을 복원 과정에서 자동 획득하지 않는다.

### M-17. 최근 출력·선택 영역을 문맥으로 복사

사용자 결과: 선택한 출력이나 최근 내용을 프로젝트·pane 정보와 함께 복사해 다른 에이전트에 붙인다.

재사용 기반: tmux copy mode·화면 read·변경 handoff 기반 있음.

해야 할 구현:

1. 선택/최근 출력 bounded read와 source metadata를 구성한다
2. 공통 gutter 제거는 사용자가 선택하게 하고 코드 indentation은 보존한다
3. tmux buffer·OSC52·system clipboard 결과 단계를 구분한다

완료를 확인할 조건:

- 선택한 범위만 복사하고 큰 출력은 truncation을 표시한다
- stdout 제어문자를 내용으로 재실행하지 않는다
- 시스템 clipboard 실패를 복사 성공으로 표시하지 않는다

검토할 기존 파일: [agent/src/bridge.rs](/Users/ochi/Documents/Projects/masil/agent/src/bridge.rs), [agent/src/managed/query.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/query.rs), [agent/src/changes.rs](/Users/ochi/Documents/Projects/masil/agent/src/changes.rs), [core/window-copy.c](/Users/ochi/Documents/Projects/masil/core/window-copy.c).

원래 계획의 추가 파일 후보: `agent/src/ui/context_copy.rs`. 생성 여부와 이름은 착수 시 정한다.

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-18. 스크롤백 검색·외부 편집기 열기

사용자 결과: 긴 출력에서 검색·선택하고 필요하면 익숙한 편집기로 내용을 연다.

재사용 기반: tmux copy mode·history·선택 유지 기반 있음.

해야 할 구현:

1. 기존 copy mode 검색과 history 탐색을 유지한다
2. 사용자 EDITOR argv로 읽기 전용 임시 snapshot을 열고 종료 후 복귀한다
3. 임시 파일 권한·취소·cleanup을 처리한다

완료를 확인할 조건:

- live output 중 선택과 읽기 위치가 유지된다
- editor 실패 후 원래 pane의 입력 모드가 복구된다
- 원본 terminal 출력이나 프로젝트 파일을 편집 결과로 덮지 않는다

검토할 기존 파일: [core/window-copy.c](/Users/ochi/Documents/Projects/masil/core/window-copy.c), [agent/src/managed/query.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/query.rs), [agent/src/ui/terminal.rs](/Users/ochi/Documents/Projects/masil/agent/src/ui/terminal.rs).

원래 계획의 추가 파일 후보: `agent/src/ui/scrollback_editor.rs`. 생성 여부와 이름은 착수 시 정한다.

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-19. 상태 근거와 마지막 갱신 표시

사용자 결과: 실행 중·입력 대기·승인 대기·끊김·미확인을 구분하고 왜 그렇게 보이는지 확인한다.

재사용 기반: freshness·binding·capability·explain 계약 있음.

해야 할 구현:

1. 상태·freshness·binding·capability의 투영을 정리한다
2. stale과 unknown을 idle/done과 시각적으로 구분한다
3. UI 문구와 machine JSON의 의미를 맞춘다

완료를 확인할 조건:

- 출력 중단만으로 완료를 선언하지 않는다
- 이전 run hook과 SSE gap 후 stale 근거로 승인·전송하지 않는다
- TUI와 모바일의 같은 event가 같은 상태로 보인다

검토할 기존 파일: [agent/src/managed/evidence.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/evidence.rs), [agent/src/detection.rs](/Users/ochi/Documents/Projects/masil/agent/src/detection.rs), [agent/src/ui/model.rs](/Users/ochi/Documents/Projects/masil/agent/src/ui/model.rs), [mobile/src/agents/status-classification.ts](/Users/ochi/Documents/Projects/masil/mobile/src/agents/status-classification.ts).

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-20. 통합 인박스의 읽음·다시 확인

사용자 결과: 승인·질문·오류·turn 종료를 한 곳에서 보고 읽음 처리하거나 재확인 대상으로 남긴다.

재사용 기반: 영속 inbox와 읽음·해결 분리 있음.

해야 할 구현:

1. 현재 shared ack와 provider 해결 상태는 보존한다
2. 개인 재확인 marker를 별도 overlay로 두어 read-all fence를 되돌리지 않는다
3. 다시 확인·해결됨·새 요청을 구별한다

완료를 확인할 조건:

- 다시 안 읽음 표시가 이미 끝난 provider 요청을 부활시키지 않는다
- 다른 client의 업무 해결 상태를 바꾸지 않는다
- 재시작 후 개인 재확인 표시가 유지된다

검토할 기존 파일: [agent/src/managed/inbox.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/inbox.rs), [agent/src/managed/operations.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/operations.rs), [agent/src/ui/inbox.rs](/Users/ochi/Documents/Projects/masil/agent/src/ui/inbox.rs).

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-21. 조용한 알림과 정확한 작업 이동

사용자 결과: 보지 않는 작업의 응답 요청만 알리고 눌렀을 때 해당 pane으로 이동한다.

재사용 기반: 알림 경로·종류 필터·중복 억제·요약 있음. macOS 알림 클릭 이동은 현재 문서상 제한.

해야 할 구현:

1. 기존 dedup·stale·focus shield에 대상별 mute와 category sound를 연결한다
2. notification target에는 안정적 logical locator와 event identity를 넣는다
3. OS가 click activation을 지원하지 않으면 inbox 진입을 안내한다

완료를 확인할 조건:

- 활성 pane 알림을 중복 울리지 않는다
- 알림 클릭 시 삭제되거나 다른 run인 대상에 잘못 입력하지 않는다
- 기기 철회·mute·상세 숨김이 이전 알림 기록과 일관된다

검토할 기존 파일: [agent/src/notify/mod.rs](/Users/ochi/Documents/Projects/masil/agent/src/notify/mod.rs), [agent/src/notify/routes.rs](/Users/ochi/Documents/Projects/masil/agent/src/notify/routes.rs), [agent/src/briefing/shield.rs](/Users/ochi/Documents/Projects/masil/agent/src/briefing/shield.rs), [mobile/src/notifications/agent-notifications.ts](/Users/ochi/Documents/Projects/masil/mobile/src/notifications/agent-notifications.ts), [mobile/src/notifications/push-manager.ts](/Users/ochi/Documents/Projects/masil/mobile/src/notifications/push-manager.ts).

원래 계획의 추가 파일 후보: `agent/src/notify/navigation.rs`. 생성 여부와 이름은 착수 시 정한다.

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-22. 자리 비운 동안의 변경 요약

사용자 결과: 돌아왔을 때 기다리는 요청·끝난 turn·실패·변경 파일을 짧게 모아 본다.

재사용 기반: inbox·changes·알림의 오래된 사건 처리 기반 있음.

해야 할 구현:

1. 이미 있는 deterministic briefing을 사용자 복귀 시점 bookmark와 연결한다
2. 사건·변경 파일·대기 요청의 중복을 제거한다
3. ready-to-merge 같은 표현은 보유 증거 범위에 맞춰 검토 대상으로 표시한다

완료를 확인할 조건:

- 복귀 시점 이후 사건만 나오며 다른 client의 읽음을 강제로 바꾸지 않는다
- LLM·외부 명령을 자동 실행하지 않는다
- 기록 누락·truncation을 요약에서 숨기지 않는다

검토할 기존 파일: [agent/src/briefing/digest.rs](/Users/ochi/Documents/Projects/masil/agent/src/briefing/digest.rs), [agent/src/briefing/redact.rs](/Users/ochi/Documents/Projects/masil/agent/src/briefing/redact.rs), [agent/src/ui/managed.rs](/Users/ochi/Documents/Projects/masil/agent/src/ui/managed.rs), [mobile/src/components/BriefingModal.tsx](/Users/ochi/Documents/Projects/masil/mobile/src/components/BriefingModal.tsx).

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-23. 지원하지 않는 동작의 이유·해결 안내

사용자 결과: 회색 버튼 옆에서 필요한 hook·버전·연결·로그인 조건을 확인한다.

재사용 기반: capability·provider 지원표·doctor 기반 있음.

해야 할 구현:

1. disabled action에 capability·binding·freshness 사유 코드를 연결한다
2. 같은 이유를 TUI·CLI JSON·mobile에서 동일하게 설명한다
3. 재진단·설정 열기·지원되는 대안으로 이동을 제공한다

완료를 확인할 조건:

- 지원하지 않는 기능을 누르기 전 이유가 보인다
- stale 해소 후 기능을 재평가한다
- 진단 버튼이 설치·인증·권한 승격을 몰래 수행하지 않는다

검토할 기존 파일: [agent/src/doctor.rs](/Users/ochi/Documents/Projects/masil/agent/src/doctor.rs), [agent/src/remote/rpc.rs](/Users/ochi/Documents/Projects/masil/agent/src/remote/rpc.rs), [agent/src/ui/managed.rs](/Users/ochi/Documents/Projects/masil/agent/src/ui/managed.rs).

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-24. 에이전트 첫 설정·진단 안내

사용자 결과: 설치된 agent를 찾고 필요한 연동을 확인한 뒤 첫 작업을 시작한다.

재사용 기반: provider 발견·integration export·doctor 기반 있음.

해야 할 구현:

1. 최초 시작에서 설치 여부·인증 확인 가능 범위·resume 지원을 읽기 전용 진단한다
2. 원래 terminal을 쓸 수 있는 비차단 안내를 만든다
3. provider별 명령 복사와 명시적 설치/로그인 시작을 구분한다

완료를 확인할 조건:

- Rust agent가 없으면 원래 terminal은 열린다
- 인증 불명을 로그인 실패로 단정하지 않는다
- 반복 실행마다 온보딩이 다시 뜨지 않는다

검토할 기존 파일: [agent/src/doctor.rs](/Users/ochi/Documents/Projects/masil/agent/src/doctor.rs), [agent/src/providers.rs](/Users/ochi/Documents/Projects/masil/agent/src/providers.rs), [agent/src/managed/integration.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/integration.rs).

원래 계획의 추가 파일 후보: `agent/src/ui/setup_guide.rs`. 생성 여부와 이름은 착수 시 정한다.

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-25. 이름 있는 에이전트 실행 프리셋

사용자 결과: provider·cwd·추가 인자·지원되는 model 옵션을 저장해 같은 환경으로 실행한다.

재사용 기반: managed start·이름·cwd·argv·layout agent 정의 있음.

해야 할 구현:

1. W05 preset 저장소에 provider/model/argv/cwd/권한 선택을 구조화한다
2. 전역 기본과 신뢰한 프로젝트 override를 구분한다
3. 최종 시작 계획을 보여준 뒤 기존 durable start로 넘긴다

완료를 확인할 조건:

- 선택한 preset의 실제 provider·cwd·권한이 시작 결과와 일치한다
- 저장된 비밀 env를 재사용하지 않는다
- 지원하지 않는 model/option은 실행 전에 설명한다

검토할 기존 파일: [agent/src/providers.rs](/Users/ochi/Documents/Projects/masil/agent/src/providers.rs), [agent/src/managed/fleet.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/fleet.rs), [agent/src/layout.rs](/Users/ochi/Documents/Projects/masil/agent/src/layout.rs).

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-26. 프로젝트 작업 배치 템플릿

사용자 결과: 구현 agent·검토 agent·셸·테스트 pane을 익숙한 배치로 연다.

재사용 기반: 선언형 layout plan/apply와 열 모드 있음.

해야 할 구현:

1. 기존 declarative layout에 이름·설명·프로젝트 기본값 UI를 붙인다
2. 역할별 agent와 staged prompt를 preview한다
3. 부분 실행 결과와 재실행 시 기존 대상 reuse를 표시한다

완료를 확인할 조건:

- 한 번 적용한 template 재시도로 agent가 중복 시작되지 않는다
- template prompt는 전송하지 않고 draft/queue에 둔다
- 일반 shell과 agent pane을 구별한다

검토할 기존 파일: [agent/src/layout.rs](/Users/ochi/Documents/Projects/masil/agent/src/layout.rs), [agent/src/ui/managed.rs](/Users/ochi/Documents/Projects/masil/agent/src/ui/managed.rs).

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-27. worktree 생성·기존 작업 열기

사용자 결과: branch와 시작점을 고르면 격리 작업을 만들고, 기존 checkout은 찾아 연결한다.

재사용 기반: worktree 생성·목록·job·agent 실행 연계 있음.

해야 할 구현:

1. 기존 worktree 열거와 create에 외부 worktree adopt를 연결한다
2. repo common-dir와 worktree identity를 확인한다
3. 원본 branch·경로·등록 상태를 preview하고 결과를 navigator에 반영한다

완료를 확인할 조건:

- 이미 있는 worktree를 채택할 때 복제하거나 branch를 바꾸지 않는다
- 같은 이름의 다른 repo를 합치지 않는다
- 등록 해제와 디스크 삭제가 구별된다

검토할 기존 파일: [agent/src/worktree/create.rs](/Users/ochi/Documents/Projects/masil/agent/src/worktree/create.rs), [agent/src/worktree/registry.rs](/Users/ochi/Documents/Projects/masil/agent/src/worktree/registry.rs), [agent/src/worktree/git.rs](/Users/ochi/Documents/Projects/masil/agent/src/worktree/git.rs).

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-28. 프로젝트 초기화·공유 파일 규칙

사용자 결과: 새 worktree에 필요한 준비 명령과 지정한 파일만 적용해 반복 설정을 줄인다.

재사용 기반: worktree setup·repo 신뢰 계약 있음.

해야 할 구현:

1. 기존 commands/copy 설정을 UI에서 preview한다
2. 복사 대상·충돌·누락·설정 신뢰 범위를 표시한다
3. setup 실패를 stage별 기록하고 retry 가능한 항목만 재실행한다

완료를 확인할 조건:

- 기존 fd 기반 symlink 방어를 유지한다
- 비밀 파일을 추측해서 복사하지 않는다
- 실패한 setup 뒤 이미 끝난 비멱등 명령을 자동 반복하지 않는다

검토할 기존 파일: [agent/src/worktree/setup.rs](/Users/ochi/Documents/Projects/masil/agent/src/worktree/setup.rs), [agent/src/worktree/create.rs](/Users/ochi/Documents/Projects/masil/agent/src/worktree/create.rs), [agent/src/worktree/helper.rs](/Users/ochi/Documents/Projects/masil/agent/src/worktree/helper.rs).

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-29. 사용하지 않는 작업 정리 미리보기

사용자 결과: 어떤 pane·worktree·branch가 영향을 받는지 확인한 뒤 종료·제거한다.

재사용 기반: worktree 사용 여부 검사·삭제 확인·durable operation 기반 있음.

해야 할 구현:

1. 정리 preview에 dirty 파일·실행 agent·lease·연결 client를 포함한다
2. 확인 직전 상태와 실행 시점 상태를 재검증한다
3. 항목별 제거/거절 결과를 남긴다

완료를 확인할 조건:

- dirty 또는 실행 중 worktree는 자동 제거되지 않는다
- preview 후 새 작업이 생기면 삭제가 중단된다
- 실패 항목 때문에 이미 정리한 항목을 다시 제거하지 않는다

검토할 기존 파일: [agent/src/worktree/remove.rs](/Users/ochi/Documents/Projects/masil/agent/src/worktree/remove.rs), [agent/src/worktree/lease.rs](/Users/ochi/Documents/Projects/masil/agent/src/worktree/lease.rs), [agent/src/worktree/registry.rs](/Users/ochi/Documents/Projects/masil/agent/src/worktree/registry.rs).

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-30. 터미널 안 변경 파일·diff 확인

사용자 결과: 현재 agent가 바꾼 파일과 diff를 빠르게 보고 원래 작업으로 돌아온다.

재사용 기반: changes 목록·파일 diff·관리 화면 경로 있음.

해야 할 구현:

1. 기존 changed-files와 diff를 agent/project 경로에 연결한다
2. 파일·hunk 단위 lazy load와 크기 제한을 둔다
3. untracked/binary/rename/submodule 표시를 정리한다

완료를 확인할 조건:

- 프로젝트를 전환해도 다른 repo의 diff가 섞이지 않는다
- 대형 diff가 입력을 막지 않는다
- 화면에서 보던 diff가 바뀌면 stale을 표시한다

검토할 기존 파일: [agent/src/managed/changes.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/changes.rs), [agent/src/changes.rs](/Users/ochi/Documents/Projects/masil/agent/src/changes.rs), [agent/src/ui/changes.rs](/Users/ochi/Documents/Projects/masil/agent/src/ui/changes.rs), [mobile/src/components/GitDiffView.tsx](/Users/ochi/Documents/Projects/masil/mobile/src/components/GitDiffView.tsx).

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-31. 파일·줄을 지정한 검토 피드백

사용자 결과: 변경 파일이나 선택 구간에 의견을 적어 구현자 또는 검토자의 초안으로 보낸다.

재사용 기반: changes --handoff가 파일 목록과 경로를 reviewer 큐에 넣는 기반 있음.

해야 할 구현:

1. diff revision·file·hunk·line 범위에 feedback을 붙인다
2. 선택한 reviewer에게 source 정보와 함께 draft를 만든다
3. 코드 변경 후 위치 재매핑 실패를 표시한다

완료를 확인할 조건:

- reviewer 선택만으로 전송하지 않는다
- 이미 바뀐 line을 현재 line인 것처럼 보내지 않는다
- 동일 feedback enqueue 재시도가 중복 항목을 만들지 않는다

검토할 기존 파일: [agent/src/managed/changes.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/changes.rs), [agent/src/managed/queue.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/queue.rs), [agent/src/ui/changes.rs](/Users/ochi/Documents/Projects/masil/agent/src/ui/changes.rs).

원래 계획의 추가 파일 후보: `agent/src/managed/review_notes.rs`. 생성 여부와 이름은 착수 시 정한다.

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-32. 작업 전 체크포인트·파일별 복원

사용자 결과: 변경 전 상태를 남기고 diff를 본 뒤 필요한 파일만 되돌린다.

재사용 기반: 별도 Git 저장소 checkpoint·파일별 preview/confirm 있음.

해야 할 구현:

1. 기존 checkpoint preview와 파일 복원을 공통 UI 동작으로 연결한다
2. session 배치 복원과 파일 rollback을 명확히 구분한다
3. 복원 전 현재 파일 backup과 충돌 이유를 보여준다

완료를 확인할 조건:

- preview 이후 파일 수정이 있으면 자동 덮어쓰지 않는다
- 허용 파일만 복원하고 untracked 사용자 파일을 지우지 않는다
- 복원 실패 후 backup으로 회복할 수 있다

검토할 기존 파일: [agent/src/checkpoint/store.rs](/Users/ochi/Documents/Projects/masil/agent/src/checkpoint/store.rs), [agent/src/checkpoint/restore.rs](/Users/ochi/Documents/Projects/masil/agent/src/checkpoint/restore.rs), [mobile/src/components/CheckpointsView.tsx](/Users/ochi/Documents/Projects/masil/mobile/src/components/CheckpointsView.tsx).

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-33. 부모·검토자·작업 의존 관계

사용자 결과: 어떤 agent가 누구의 결과를 기다리는지 보고 검토 요청과 결과를 연결한다.

재사용 기반: coordinator·상태 wait·handoff 기반 있음. 일반 Task DAG는 별도 설계 대상.

해야 할 구현:

1. parent/reviewer/blocked-by 관계를 작은 versioned 모델로 저장한다
2. 실행 성공 증거와 사용자가 선언한 작업 완료를 분리한다
3. 관계 조회·이동·수동 상태 변경을 제공한다

완료를 확인할 조건:

- 순환 의존은 거절한다
- agent idle이 후속 작업을 자동 실행시키지 않는다
- 다른 host 연결이 끊겨도 관계 자체는 남고 상태만 stale이 된다

검토할 기존 파일: [agent/src/managed/operations.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/operations.rs), [agent/src/managed/changes.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/changes.rs), [agent/src/ui/managed.rs](/Users/ochi/Documents/Projects/masil/agent/src/ui/managed.rs).

원래 계획의 추가 파일 후보: `agent/src/managed/task_links.rs`. 생성 여부와 이름은 착수 시 정한다.

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-34. 반복 실패 재시도 차단

사용자 결과: 같은 작업의 실행 실패가 반복되면 멈추고 마지막 오류·재시도 횟수를 보여준다.

재사용 기반: durable receipt·결과 모름 처리 기반 있음. 반복 실패 정책은 보강 제안.

해야 할 구현:

1. 기존 semantic circuit breaker와 dispatch 실패 counter를 별도 domain으로 둔다
2. receipt가 실행 전 실패를 증명할 때만 제한된 retry를 허용한다
3. 반복 실패 시 멈추고 원인·수동 재시도·해제 범위를 표시한다

완료를 확인할 조건:

- 네트워크 timeout을 model 작업 실패로 세지 않는다
- unknown 실행 결과는 새 operation으로 재전송하지 않는다
- 기존 guard의 focus exemption과 사용자 설정을 바꾸지 않는다

검토할 기존 파일: [agent/src/managed/operations.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/operations.rs), [agent/src/managed/durable.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/durable.rs), [agent/src/guard/breaker.rs](/Users/ochi/Documents/Projects/masil/agent/src/guard/breaker.rs).

원래 계획의 추가 파일 후보: `agent/src/managed/dispatch_guard.rs`. 생성 여부와 이름은 착수 시 정한다.

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-35. 저장한 호스트를 한 목록에서 보기

사용자 결과: 로컬·SSH agent를 함께 찾고 호스트와 작업을 빠르게 바꾼다.

재사용 기반: 등록 endpoint 통합 목록·조작 기반 있음.

해야 할 구현:

1. saved endpoint를 navigator와 host 목록의 동일한 logical identity로 표시한다
2. local/SSH/mobile gateway와 연결 상태를 구별한다
3. 추가·이름 변경·삭제에 host별 설정 소유권을 적용한다

완료를 확인할 조건:

- 한 host를 지워도 다른 host 설정은 보존된다
- 저장만으로 원격 daemon을 시작하지 않는다
- endpoint alias 변경이 다른 host의 기록을 가져오지 않는다

검토할 기존 파일: [agent/src/managed/endpoints.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/endpoints.rs), [agent/src/managed/fleet.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/fleet.rs), [mobile/src/hosts/HostRuntimeController.ts](/Users/ochi/Documents/Projects/masil/mobile/src/hosts/HostRuntimeController.ts).

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-36. 호스트별 독립 재접속·상태 복구

사용자 결과: 한 머신이 끊겨도 다른 작업을 계속 보고, 재연결 시 최신 상태를 확인한다.

재사용 기반: stale 표시·endpoint 오류·읽기 전용 재연결 기반 있음.

해야 할 구현:

1. 기존 links coordinator의 host별 backoff와 boot epoch를 재사용한다
2. 마지막 갱신 시각과 stale 읽기 상태를 노출한다
3. 재접속 뒤 replica/receipt를 동기화한 후 mutation을 허용한다

완료를 확인할 조건:

- host 하나 장애가 다른 host 갱신을 멈추지 않는다
- reconnect가 새 agent나 원격 server를 시작하지 않는다
- 재접속 후 같은 event를 다시 알리지 않는다

검토할 기존 파일: [agent/src/managed/links.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/links.rs), [agent/src/managed/endpoints.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/endpoints.rs), [mobile/src/hosts/HostRuntimeController.ts](/Users/ochi/Documents/Projects/masil/mobile/src/hosts/HostRuntimeController.ts).

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-37. 폰 알림에서 해당 에이전트로

사용자 결과: 폰에서 기다리는 요청을 확인하고 해당 대화·TUI로 돌아간다.

재사용 기반: 모바일 앱·E2EE 원격·push·대화/terminal view 있음.

해야 할 구현:

1. 기존 deep link resolver에 endpoint/session logical target을 연결한다
2. 앱 종료 상태에서 host hydrate 후 대상 조회 순서를 보장한다
3. 지워진 대상과 연결 불가 시 inbox/기록으로 이동한다

완료를 확인할 조건:

- 다른 host의 같은 pane ID로 열리지 않는다
- 늦게 도착한 알림이 새 run에 입력을 보내지 않는다
- 이미 열린 모바일 화면을 무관한 reconnect가 빼앗지 않는다

검토할 기존 파일: [mobile/src/notifications/push-manager.ts](/Users/ochi/Documents/Projects/masil/mobile/src/notifications/push-manager.ts), [mobile/src/notifications/agent-notifications.ts](/Users/ochi/Documents/Projects/masil/mobile/src/notifications/agent-notifications.ts), [mobile/src/hosts/HostRuntimeController.ts](/Users/ochi/Documents/Projects/masil/mobile/src/hosts/HostRuntimeController.ts).

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-38. 여러 client의 보기·입력 충돌 조정

사용자 결과: 데스크톱과 폰이 다른 작업을 보아도 각자 위치를 유지하고 입력 대상·크기 소유권을 알 수 있다.

재사용 기반: tmux multi-client·client별 view·모바일 크기 비변경 정책 있음.

해야 할 구현:

1. 보기 위치와 active-input ownership을 별도 모델로 표현한다
2. managed 입력과 native live terminal의 기존 권한 경계를 문서화한다
3. 명시적 입력권 가져오기·만료·재연결 시 observer 상태를 제공한다

완료를 확인할 조건:

- 두 client의 UI 선택이 서로 이동하지 않는다
- 재접속한 오래된 client가 입력권을 자동 회수하지 않는다
- managed owner token으로 raw tmux 외부 client 입력까지 제어한다고 약속하지 않는다

검토할 기존 파일: [agent/src/ui/client_view.rs](/Users/ochi/Documents/Projects/masil/agent/src/ui/client_view.rs), [agent/src/remote/terminal_stream.rs](/Users/ochi/Documents/Projects/masil/agent/src/remote/terminal_stream.rs), [agent/src/remote/rpc.rs](/Users/ochi/Documents/Projects/masil/agent/src/remote/rpc.rs), [mobile/src/components/LiveTerminalTab.tsx](/Users/ochi/Documents/Projects/masil/mobile/src/components/LiveTerminalTab.tsx).

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-39. 검색되는 설정·바로 반영

사용자 결과: 설정 이름·동작으로 검색하고 재시작 필요 여부를 보며 바꾼다.

재사용 기반: 설정 TUI·언어·theme 저장 기반 있음.

해야 할 구현:

1. W01 공통 catalog를 검색/변경 출처/적용 시점 표시로 확장한다
2. host 설정과 device 표시 설정을 구별한다
3. 저장 성공 후 적용하고 실패 시 이전 값을 유지한다

완료를 확인할 조건:

- 검색으로 자동 복원 opt-out에 도달한다
- local-only 설정을 원격 host에 잘못 쓰지 않는다
- restart 필요 항목은 즉시 반영됐다고 표시하지 않는다

검토할 기존 파일: [agent/src/ui/settings/catalog.rs](/Users/ochi/Documents/Projects/masil/agent/src/ui/settings/catalog.rs), [agent/src/ui/settings/mod.rs](/Users/ochi/Documents/Projects/masil/agent/src/ui/settings/mod.rs), [agent/src/ui/settings/store.rs](/Users/ochi/Documents/Projects/masil/agent/src/ui/settings/store.rs), [mobile/src/app/settings.tsx](/Users/ochi/Documents/Projects/masil/mobile/src/app/settings.tsx).

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-40. 읽기 쉬운 상태·자동 테마·정보 밀도

사용자 결과: 밝고 어두운 환경과 좁은 terminal에 맞춰 표시하고 상태를 색·기호로 구분한다.

재사용 기반: 영어/한국어·테마·좁은 화면·상태줄 위치 기능 있음.

해야 할 구현:

1. 기존 theme token과 plugin theme 적용을 재사용한다
2. compact/comfortable density와 ASCII fallback을 view preference로 둔다
3. terminal color capability와 모바일 typography 차이를 반영한다
4. theme preference auto/light/dark/named를 정의하고 명시적 선택을 auto보다 우선한다
5. terminal의 지원되는 배경/색상 신호와 mobile OS appearance 변경을 받아 theme를 갱신한다. 신호 미지원 시 저장된 fallback을 쓰고 지원 상태를 표시한다

완료를 확인할 조건:

- 색상을 구분하지 않아도 상태를 읽을 수 있다
- 좁은 terminal과 큰 글꼴에서 선택·버튼이 남는다
- theme 실패는 기본값으로 되돌아가고 입력은 유지된다
- auto에서 밝음/어두움 전환이 재실행 없이 반영되고 다른 client의 theme를 바꾸지 않는다
- 수동 theme는 OS/terminal 신호 변화와 재시작 후에도 유지된다. 신호 없음 fixture는 fallback을 검증한다

검토할 기존 파일: [agent/src/ui/settings/catalog.rs](/Users/ochi/Documents/Projects/masil/agent/src/ui/settings/catalog.rs), [agent/src/native_ui.rs](/Users/ochi/Documents/Projects/masil/agent/src/native_ui.rs), [mobile/src/theme/ThemeProvider.tsx](/Users/ochi/Documents/Projects/masil/mobile/src/theme/ThemeProvider.tsx).

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-41. 한국어 IME·prefix 입력 보정

사용자 결과: 후보창 위치가 pane을 따르고 prefix 명령을 친 뒤 원래 입력 언어로 돌아온다.

재사용 기반: Unicode 편집·한국어 UI 기반 있음. OS별 IME 보정은 별도 확인 대상.

해야 할 구현:

1. 기존 한글 검색과 실제 OS 입력기 문제를 분리해 재현한다
2. Masil 소유 단축키에만 한영 오입력 alias를 적용한다
3. 조합 중 키를 소비하거나 native provider에 들어갈 문자열을 수정하지 않는다
4. pane·popup의 composition cursor 좌표를 실제 terminal cursor로 전달하는 경로를 확인하고 offset/resize/scroll 오류를 수정한다. native TUI cursor를 임의 위치로 덮지 않는다
5. 지원 macOS 로컬 client에서 opt-in 입력 소스 bridge가 prefix 진입 시 원래 input source와 frontmost terminal/client identity를 보관하고 명령 종료·취소·timeout 뒤 같은 focus일 때만 복귀한다
6. 다른 앱/창으로 focus가 이동하면 OS 전환을 중단하고 해당 client로 돌아왔을 때 현재 입력 소스와 사용자 수동 변경 여부를 재검증한다. SSH server가 client OS 입력기를 직접 변경하지 않도록 로컬 bridge capability를 구분한다

완료를 확인할 조건:

- 한글 조합·붙여넣기·bracketed paste가 손상되지 않는다
- macOS terminal·SSH·Linux에서 지원 범위를 명시한다
- prefix 처리와 일반 입력의 회귀를 자동/수동 fixture로 검증한다
- 지원 macOS terminal 실기에서 split/popup/resize 후 한글 후보창이 현재 입력 pane의 cursor를 따른다는 재현 증거를 남긴다
- opt-in 상태의 prefix 성공·취소·timeout에서 이전 언어로 복귀하며 다른 창 전환·수동 언어 변경은 덮어쓰지 않는다
- 단축키 alias 테스트만 통과한 상태를 후보창/입력 소스 복귀 완료로 세지 않는다. 지원 macOS 조합 최소 하나에서 두 동작 모두 확인한다

검토할 기존 파일: [agent/src/finder.rs](/Users/ochi/Documents/Projects/masil/agent/src/finder.rs), [core/input-keys.c](/Users/ochi/Documents/Projects/masil/core/input-keys.c), [core/tty-keys.c](/Users/ochi/Documents/Projects/masil/core/tty-keys.c), [core/tty.c](/Users/ochi/Documents/Projects/masil/core/tty.c), [core/screen-redraw.c](/Users/ochi/Documents/Projects/masil/core/screen-redraw.c).

원래 계획의 추가 파일 후보: `agent/src/platform/macos_input_source.rs`, `tests/test_ime_cursor.py`. 생성 여부와 이름은 착수 시 정한다.

활성화 계약: OS 입력기 강제 전환은 지원 환경에서만 별도 opt-in. 기본은 조합 보존.

### M-42. 검색되는 키 도움말·마우스 동등 조작

사용자 결과: 단축키를 몰라도 메뉴로 같은 일을 하고 필요할 때 명령과 키를 검색한다.

재사용 기반: tmux 기본 키·마우스 메뉴·drag·관리 화면 도움말 있음.

해야 할 구현:

1. 현재 key table과 사용자 override를 반영한 도움말을 만든다
2. action ID를 keyboard와 mouse에서 공유한다
3. 충돌 단축키는 덮어쓰기 전에 표시한다

완료를 확인할 조건:

- 문서의 키와 실제 활성 키가 일치한다
- 기존 native bindings와 C-b prefix를 유지한다
- mouse 없이 모든 새 UI 동작에 도달한다

검토할 기존 파일: [agent/src/ui/palette.rs](/Users/ochi/Documents/Projects/masil/agent/src/ui/palette.rs), [agent/src/ui/settings/catalog.rs](/Users/ochi/Documents/Projects/masil/agent/src/ui/settings/catalog.rs), [core/masil-ui-layer.conf](/Users/ochi/Documents/Projects/masil/core/masil-ui-layer.conf).

활성화 계약: 기존 기능 유지 후 단계별 활성화.

### M-43. 음성으로 초안 작성

사용자 결과: 길거나 모바일에서 입력하기 힘든 지시를 받아쓰기한 뒤 확인해서 보낸다.

재사용 기반: dictation·draft·모바일 음성 경로 있음.

해야 할 구현:

1. 기존 transcription 결과를 W05 composer draft로 연결한다
2. 녹음·전사·초안 추가의 단계를 표시한다
3. 취소·권한 거절·host 전사 실패와 음성 임시파일 cleanup을 처리한다

완료를 확인할 조건:

- 전사 완료만으로 prompt가 보내지지 않는다
- 마이크는 명시적 누름과 권한 허용 후에만 켜진다
- 화면 전환 뒤 늦게 온 결과가 다른 agent 초안에 붙지 않는다

검토할 기존 파일: [agent/src/managed/dictation.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/dictation.rs), [agent/src/remote/voice.rs](/Users/ochi/Documents/Projects/masil/agent/src/remote/voice.rs), [mobile/src/voice/useVoiceDictation.ts](/Users/ochi/Documents/Projects/masil/mobile/src/voice/useVoiceDictation.ts).

활성화 계약: 기본 OFF. 사용자 동작으로 녹음 시작.

### M-44. 유휴 에이전트 선택적 휴면

사용자 결과: 오래 쓰지 않은 완료 agent를 쉬게 하고 돌아오면 같은 대화를 다시 연다.

재사용 기반: resume·run 확인 기반 있음. 자동 휴면 정책은 별도 설계 대상.

해야 할 구현:

1. 검증 가능한 idle·native resume ref·활성 client·자식 작업·대기 prompt 조건으로 후보를 계산한다
2. 중단 직전 generation/input/lease를 재검증하고 racing input이면 취소한다
3. hibernated 상태와 wake 결과를 기존 durable restore에 연결한다

완료를 확인할 조건:

- working/blocked/approval/subagent/다른 client 사용 중에는 중단하지 않는다
- resume 불가 provider는 후보에서 제외한다
- wake 재시도가 중복 실행되지 않고 기존 staged prompt는 자동 전송하지 않는다

검토할 기존 파일: [agent/src/managed/store.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/store.rs), [agent/src/managed/resident.rs](/Users/ochi/Documents/Projects/masil/agent/src/managed/resident.rs), [agent/src/providers.rs](/Users/ochi/Documents/Projects/masil/agent/src/providers.rs).

원래 계획의 추가 파일 후보: `agent/src/managed/hibernation.rs`, `tests/test_hibernation.py`. 생성 여부와 이름은 착수 시 정한다.

활성화 계약: 기본 OFF. provider별 graceful stop/resume 검증 후에만 노출.


## 8. 재개 시 권장 순서

아래 순서는 이번 문서의 제안이다. 승인한 44개 범위를 축소하거나 새로운 기능을 추가하지 않는다.

1. **M-01·M-02의 남은 완료 조건.** M-02의 inventory 상한은 2026-11-28에 완료했다. interrupted layout까지 마무리하면 이후 template·휴면·대규모 workspace에 같은 복원 기반을 사용할 수 있다.
2. **M-13·M-14·M-15.** 전송 경계 보정, 영속 초안, queue 편집, 지시 preset을 순서대로 연결한다. M-16·M-31·M-43이 이 초안 모델을 사용한다.
3. **M-19–M-24.** 기존 M-11 사건 모델을 이용해 상태 근거, 개인 재확인, 알림, 복귀 요약, 지원 이유, 첫 설정 안내를 연결한다.
4. **M-25–M-29.** 실행 preset, layout template, worktree 생성·채택·setup·정리를 연결한다. 모든 실행과 정리는 미리보기 및 현재 상태 재검증을 거친다.
5. **M-16–M-18 및 M-30–M-32.** 파일 첨부·복사·scrollback·diff·줄별 feedback·파일 복원을 완성한다. 저장소 identity와 파일 revision을 공통으로 다룬다.
6. **M-33·M-34.** 작은 작업 관계 모델과 dispatch 반복 실패 억제를 연결한다. 범용 자동 실행 DAG나 기존 semantic guard의 재설계로 확대하지 않는다.
7. **M-35–M-38.** 원격 host 관리, host별 재접속, 모바일 deep link, 입력권을 통합한다. M-13 모바일 구현 단계에서 필요한 wire identity는 미리 설계할 수 있다.
8. **M-39–M-44.** 설정 검색, 자동 theme, IME, 도움말, 음성, 휴면을 완성한다. 설정·theme·도움말은 독립 작업이 가능하지만, 음성은 초안, 휴면은 복원 계약에 의존한다.
9. **전체 통합 검증과 문서 정리.** 개별 기능의 통과 기록 외에 terminal/SSH/mobile 다중 client와 중단·재시작 조합을 검증한다. 설치·배포는 별도 실행 범위로 다룬다.

각 단계는 데이터 계약, 사용자 진입점, 예외 처리, 검증을 함께 닫는 작은 커밋으로 나눈다. helper 함수만 추가한 상태와 실제 사용자 기능의 완료를 구분한다.

## 9. 검증 결과와 재현 지점

### 마지막 제품 커밋의 검증

- warning 없는 release build와 agent smoke 검증.
- `make test-ci`: 123개 통과. 마지막 실행은 651.193초. 초기 실패였던 private test server 정리 경쟁을 보정한 후 통과했다.
- location Rust 테스트 23개, UI 245개 통과. UI에는 기존 ignored 2개가 있다.
- resident 48개, fleet 9개 통과.
- 기존 제목 관련 테스트 9개와 최종 release의 실제 PTY 제목 렌더링 테스트 통과.
- test helper 실행 경로의 공백·작은따옴표 보정을 포함한 최종 관련 테스트 6개 통과. 전체 gate에는 종료 대기 보정이 포함됐으며, 실행 중 추가한 경로 처리 보정은 별도 focused 실행으로 확인했다.
- 형식 검사, Python 구문 검사, `git diff --check` 통과. 이 수치들은 서로 겹치는 suite를 포함하므로 합산해 고유 테스트 개수로 제시하지 않는다.

M-12에서 전체 Rust suite와 전체 모바일 suite를 새로 통과했다고 주장하지 않는다. 이번 변경에 맞는 Rust suite와 공개 gate를 실행했다. 실제 PTY 검증과 이전 단계의 호환 검증도 모든 OS·terminal 조합의 보장은 아니다.

### 다시 실행할 때

저장소 루트에서 공개 gate를 실행한다.

```sh
make test-ci
```

Rust 변경 영역에 맞는 suite를 실행한다. M-12 관련 예:

```sh
env -u LIBRARY_PATH cargo test --locked --manifest-path agent/Cargo.toml managed::location
env -u LIBRARY_PATH cargo test --locked --manifest-path agent/Cargo.toml ui::
env -u LIBRARY_PATH cargo test --locked --manifest-path agent/Cargo.toml managed::resident
env -u LIBRARY_PATH cargo test --locked --manifest-path agent/Cargo.toml managed::fleet
```

모바일 변경 시에는 `npm --prefix mobile run typecheck`와 `npm --prefix mobile test`, wire/relay 변경 시에는 `make test-relay`를 추가한다. 더 넓은 로컬 gate인 `make test`는 baseline과 Python 의존성 등 환경을 먼저 확인한다. 공개 `test-ci`는 private upstream clone이나 선택적 Python 시각화 패키지를 필수로 삼지 않는다.

새 공개 테스트는 [Makefile](/Users/ochi/Documents/Projects/masil/Makefile)의 명시적 목록과 [.gitignore](/Users/ochi/Documents/Projects/masil/.gitignore)의 허용 목록을 함께 확인한다. 로컬 ignored 테스트가 자동으로 CI에 포함된다고 가정하지 않는다. Rust edition은 2024다.

### 로컬 검증 로그

다음 로그는 현재 workspace의 비추적 build 산출물이다. 새 checkout에서 자동으로 제공되는 문서는 아니다.

- [공개 gate 123개 결과](/Users/ochi/Documents/Projects/masil/.build/logs/m12-public-checkpoint.log)
- [location 테스트](/Users/ochi/Documents/Projects/masil/.build/logs/m12-location-final.log)
- [UI 테스트](/Users/ochi/Documents/Projects/masil/.build/logs/m12-ui.log)
- [resident 테스트](/Users/ochi/Documents/Projects/masil/.build/logs/m12-managed-resident-tests.log)
- [fleet 테스트](/Users/ochi/Documents/Projects/masil/.build/logs/m12-managed-fleet-tests.log)
- [최종 release 실제 PTY 렌더링](/Users/ochi/Documents/Projects/masil/.build/logs/m12-visual-final.log)
- [최종 fixture 보정 검증](/Users/ochi/Documents/Projects/masil/.build/logs/m12-teardown-final.log)

## 10. 커밋별 변경 기록

기준선은 `4a07fabdc17616874c79eaf6e2d5eb0734e74cc5`다. 아래는 이 작업의 커밋이며, 뒤의 기능이 앞의 identity·저장·복원 계약에 의존한다.

| 커밋 | 변경 |
|---|---|
| `ef4130d` | 구현 계약과 기능별 완료 기록을 시작했다. |
| `00bb00b` | 복원·자동 저장 정책과 서버별 snapshot 격리를 추가했다. |
| `b382a02` | 일반 재진입에서 마지막 live session에 연결한다. |
| `1b68586` | 예약 pane에서 durable native resume를 실행한다. |
| `7ea3760` | cold startup 복원과 최초 자동 저장을 연결했다. |
| `c282f12` | 명시적 종료와 서버 shutdown을 구별해 복원 제외를 영속화했다. |
| `02ec8bb` | 프로젝트·agent 복원 제외 설정을 저장한다. |
| `c7e3016` | 명시적으로 선택한 client의 view를 정확히 resolve한다. |
| `4bd7a36` | 복원 보고서와 실패 대상만의 재시도를 제공한다. |
| `c56aae6` | 저장본 미리보기와 자동 보관 한도를 추가했다. |
| `874831c` | 저장한 native 대화를 검색·복사·재개한다. |
| `16473d6` | Claude·Codex 외부 이력 조회를 opt-in으로 추가했다. |
| `1068b00` | focus 재접속에서도 원래 대상 boot를 유지한다. |
| `7d245e8` | 정확한 session/window/link membership으로 focus한다. |
| `4bf8c21` | 기존 팔레트에 통합 Go To를 연결했다. |
| `de45fff` | profile별 최근 작업과 뒤로/앞으로를 저장한다. |
| `4a600ed` | 프로젝트·worktree 그룹, 고정·접기 상태를 저장한다. |
| `353b049` | terminal별 보기 상태와 revision 충돌 처리를 추가했다. |
| `78cc799` | durable incident identity로 attention을 순회한다. |
| `718c2a5` | identity를 검증한 host·project·branch 제목을 표시한다. |

## 11. 다음 작업 시작 체크리스트

- [ ] 현재 branch, HEAD, 작업 트리와 다른 작업자의 변경을 확인한다. 이 문서의 `718c2a5`는 제품 checkpoint이며 영구적인 최신 HEAD를 뜻하지 않는다.
- [ ] 이번에 재개할 기능 범위를 정하고 해당 카드의 완료 조건을 읽는다. 사용자 중단 요청은 새 재개 요청 전까지 유지한다.
- [ ] M-13 초안 모델(6.1)을 M-16·M-31·M-43이 그대로 쓰는지 확인한다. M-01·M-02·M-13·M-14는 완료했다.
- [ ] 저장 데이터의 소유자, identity, revision, 보관·삭제 조건을 먼저 정한다.
- [ ] 사용자가 보는 동작과 실패·충돌·unknown 처리까지 같은 구현 범위에 포함한다.
- [ ] 새 공개 테스트의 추적 여부와 gate 포함 여부를 확인한다.
- [ ] 기존 user config, native prefix, approval, sandbox, 원격 opt-in 경계를 보존한다.
- [ ] 의미 있는 단위로 구현·검증·검토하고 커밋한다. 새로운 테스트 실패를 성공으로 간주하거나 경고를 숨기지 않는다.
- [ ] 완료한 카드만 누적 ledger에 반영하고 남은 제약을 명시한다.

문서 작성 시점에는 추가 제품 구현, 배포, PR 생성, push를 수행하지 않았다.
