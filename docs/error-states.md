# Error States — UX 명세서

> **Status**: 인수 기준 (글이 코드보다 먼저). PLAN.md v0.6 §5.5 정합.
> **원칙**: *"고장은 조용히 알리고, 고치는 한 줄을 함께 보여준다."*
> **v0.6 정합**: 5종 에러 카탈로그 (E1–E5) 와 doctor 자동 실행 트리거 (§3.6) 자체는 변경 없음. `nerv doctor` 구현은 `crates/nerv-cli` 의 `cmd_doctor()` 자족 (도메인 규칙 수집·필터링·포맷팅 한 곳). `crates/nerv-diag` (upstream fig_diagnostic 흡수분)는 배선 없이 방치된 것이 확인되어 제거. spec 경로는 `specs-prebuilt/` → `~/Library/Caches/nerv/specs/` 이동 (PRD §8 / §11 보강).

---

## 1. 설계 원칙

1. **자동 감지 우선** — `nerv doctor` 를 사용자가 *직접 실행하지 않아도* 시스템이 먼저 알린다.
2. **시끄럽지 않게** — 프롬프트를 가리거나 입력을 막지 않는다. 회색 1줄 + 디바운스.
3. **조치 1줄 동봉** — *어디가 문제인지* 가 아니라 *무엇을 치면 고쳐지는지* 를 보여준다.
4. **차라리 비활성** — 의심스러운 상태에서는 자동완성을 *조용히 끈다*. 잘못된 추천보다 추천 없는 게 낫다.
5. **사용자 데이터 보호** — 어떤 에러도 `.zshrc` 등 사용자 파일을 손상시키지 않는다.

---

## 2. 5종 에러 상태 (확정 카탈로그)

| ID | 상황 | 감지 시점 | 수단 | 사용자 화면 |
|----|------|----------|------|------------|
| **E1** | `nervd` 데몬 미기동 | ZLE widget 첫 키 입력 시 UDS 연결 실패 | `connect(2)` `ECONNREFUSED` 또는 소켓 부재 | 회색 1줄 hint (§3.1) |
| **E2** | spec 파일 손상 / 파싱 실패 | 데몬 시작 시 + lazy load 시 | JSON parse error (`nerv-engine::spec_loader`, M0-6 = upstream `loadSpec.ts` 포팅분) | 해당 spec만 비활성, stderr 1줄 (§3.2) |
| **E3** | zsh < 5.8 | `nerv init zsh` 실행 시 | `$ZSH_VERSION` 비교 | stderr 경고 + `exit 0`, 자동완성 비활성 (§3.3) |
| **E4** | ZLE 위젯 충돌 | `nerv init zsh` 실행 시 + 데몬 시작 시 | 환경 변수 / 알려진 시그니처 휴리스틱 | stderr 경고 + URL (§3.4) |
| **E5** | spec 버전 불일치 | 데몬 시작 시 | primary 층 디렉터리의 `manifest.json` schema 버전 vs 데몬 빌드 버전 | stderr 1줄 + `doctor` (§3.5) |

위 5개 외의 모든 에러는 **fail-quiet** — 자동완성을 끄고 stderr 한 줄 + 다음 키 입력에 영향 없음.

---

## 3. 케이스별 상세

### 3.1 E1 — `nervd` 데몬 미기동

**감지**:

- ZLE widget 이 UDS (`~/Library/Caches/nerv/nervd.sock`) 에 connect 시도.
- 실패 사유: 소켓 파일 부재 / `ECONNREFUSED` / `EACCES`.

**소켓·PID 파일 소유** (소켓 파일 부재를 데몬끼리 만들지 않는다):

- 그 경로에서 이미 응답하는 데몬이 있으면 새 `nervd` 는 어떤 파일도 건드리지 않고
  `another nervd is already serving …` 을 stderr 에 남긴 뒤 exit 0 으로 물러난다. 기동 직후와
  소켓 파일을 지우기 직전, 두 번 확인한다. `nerv start` 는 start lock 으로 이 경우에 닿지 않지만,
  `nervd` 직접 실행과 `brew services` 는 lock 을 거치지 않는다. `brew services` 는
  `keep_alive successful_exit: false` 라 비정상 종료 때만 재시작하므로, 이렇게 물러난 데몬을
  10초마다 다시 띄우지 않는다.
- 아무도 응답하지 않는 소켓 파일(죽은 데몬이 남긴 것)만 지우고 새로 bind 한다.
- 종료 때는 bind 때와 inode 가 같은 소켓 파일과 자기 pid 가 적힌 PID 파일만 지운다. 경로만 보고
  지우면, 업그레이드 뒤 남은 옛 데몬이 종료하면서 새 데몬의 소켓 파일을 지운다. 그러면 새 데몬은
  살아 있는데 아무도 접속하지 못하고 `nerv stop` 도 그 데몬을 찾지 못한다(2026-12-08 실측).

**사용자 화면** (입력 라인 *아래* 회색 1줄):

```
[nerv] daemon not running — run: nerv start
```

**규칙**:

- **죽을 때마다 1회 표시**하고, 데몬이 응답하지 않는 동안에는 반복하지 않는다. 셸 수명에 1회가
  아니다 — 그러면 한 시간 뒤 다시 죽은 데몬이 침묵 속에 묻힌다. 계속 죽었다 살아나는 데몬은
  **1분에 1회**로 묶는다 (backoff).
- **셸이 뜬 직후 3초는 침묵한다** (자동 기동이 켜져 있을 때). 새 셸은 데몬을 백그라운드로 띄우므로
  bind 전에 친 키는 장애가 아니다. 그 동안은 아무것도 latch 하지 않아, 끝내 안 뜬 데몬은 3초 뒤
  첫 키에 안내된다. `NERV_AUTOSTART=0` 이면 즉시 안내.
- 줄은 `zle -M` 으로 그린다. `zle -R` 상태줄은 위젯이 끝나는 순간 zle 이 지워서 읽을 수 없었다.
  안내는 데몬이 응답하지 않는 동안 화면에 남는다.
- ZLE 가 5초 동안 추가 connect 시도하지 않음 (재연결 폭주 방지).
- 사용자가 키 입력 계속 가능 — 자동완성 단순 비활성.
- `nerv start` 성공 후 다음 키부터 자동 복구. 그 키의 응답에 행이 있으면 팝업이 곧 복구
  신호이고(팝업 페인트가 아래 줄을 지운다), 행이 없으면 `[nerv] daemon is back` 1줄이 뜬다.
  이 줄은 그 다음 키에 사라진다. 정상 상태에서는 어떤 줄도 추가되지 않는다.

**테스트**:

```
GIVEN: nervd 미기동
WHEN: zsh 세션에서 git ⎵
THEN:
  - 입력 차단 없음
  - 1줄 표시, 계속 타이핑해도 화면에 남고 반복되지 않음
  - nerv start 후 행 없는 키 → `[nerv] daemon is back`, 그 다음 키에 사라짐
  - 1분 안에 다시 죽으면 안내 없음
  (e2e = scripts/e2e-zle-daemon-notice.py)
```

---

### 3.2 E2 — spec 파일 손상 / 파싱 실패

**감지**:

- 데몬이 `~/Library/Caches/nerv/specs/<name>.json` 을 lazy load 할 때 JSON parse error 또는 schema mismatch.
- 데몬 시작 시 manifest 와 실제 파일 sha256 mismatch.

  > v0.6: spec 디렉터리 경로가 v0.5 의 `specs-prebuilt/` (저장소 내) → `~/Library/Caches/nerv/specs/` (사용자 캐시) 로 이동. PRD §8 의 저장소 구조 정합.

**사용자 화면**:

- 해당 spec **만** 비활성 — 다른 spec 의 자동완성은 정상.
- stderr (데몬 로그 `~/Library/Logs/nerv/nervd.log`):
  ```
  [nerv] spec disabled: docker — invalid JSON at line 142 (run `nerv doctor` for details)
  ```
- 사용자 인터랙티브 셸에는 *직접 표시하지 않음* — soft fail. `nerv doctor` 가 항목으로 보고.

**규칙**:

- 한 spec 의 손상이 데몬 전체를 죽이지 않는다.
- 손상 spec 은 `nerv spec list` 에 `docker (disabled — corrupt)` 로 표기.
- 다음 데몬 재시작 또는 `brew upgrade nerv` 시 재시도. (v1.0 에서는 spec 이 바이너리에 내장 — 별도 spec 갱신 명령 없음. PLAN.md GO 조건 ① 정합.)

**테스트**:

```
GIVEN: ~/Library/Caches/nerv/specs/docker.json 의 마지막 } 를 제거 (의도적 손상)
WHEN: nervd 시작 + git/docker 자동완성 시도
THEN:
  - git 자동완성 정상
  - docker 자동완성 비활성 (제안 0개)
  - nerv doctor 가 "docker: disabled — corrupt JSON" 표시
  - nervd 프로세스 살아있음
```

---

### 3.3 E3 — zsh < 5.8

**감지**: `nerv init zsh` 가 `$ZSH_VERSION` 환경 변수를 파싱.

```bash
# 의사코드
zver="${ZSH_VERSION:-unknown}"
if ! version_ge "$zver" "5.8"; then
  warn_and_exit_zero
fi
```

**사용자 화면** (stderr):

```
[nerv] zsh 5.8+ required (current: 5.6.2) — please upgrade.
       Suggested: brew install zsh && chsh -s $(brew --prefix)/bin/zsh
       Autocomplete will be disabled until zsh is upgraded.
```

**규칙**:

- `exit 0` — `eval "$(nerv init zsh)"` 가 비-0 종료 시 사용자 `.zshrc` 가 깨질 수 있음. 따라서 정상 종료하되 hook 출력은 빈 문자열.
- macOS 기본 zsh (보통 5.9+) 면 통과.
- bash/sh 환경에서 `nerv init zsh` 를 잘못 실행해도 same — `exit 0` + 셸 안내 메시지.

**테스트**:

```
GIVEN: ZSH_VERSION=5.6.2 (시뮬레이션)
WHEN: eval "$(nerv init zsh)"
THEN:
  - exit code 0
  - stderr 위 메시지 표시
  - .zshrc 에 마커 블록 추가되지 않음
  - 다음 zsh 세션이 정상 시작됨 (에러 0)
```

---

### 3.4 E4 — ZLE 위젯 충돌

**감지** (`nerv init zsh` 실행 시 + 데몬 시작 시 두 단계):

`init zsh` 단계 — 환경에서 알려진 라이벌 도구의 흔적 검사:

- `$ZSH_AUTOSUGGEST_USE_ASYNC` 정의 → zsh-autosuggestions 사용 중
- `$_FZF_COMPLETION_DIR` 정의 → fzf completion 사용 중
- `$FZF_DEFAULT_OPTS` 정의 → fzf (general) 사용 중
- `$STARSHIP_SHELL` 정의 → starship prompt (참고용 표시, 충돌 아님)

데몬 시작 단계 — ZLE 진단 ping (`zle -lL` 출력 분석) 으로 widget 등록 충돌 검사.

**사용자 화면** (stderr, init zsh 시):

```
[nerv] detected zsh-autosuggestions — Nerv runs alongside but key bindings may conflict.
       See: https://nerv.sh/docs/conflicts
```

여러 도구가 감지되면 모두 1줄씩.

**규칙**:

- 차단하지 않음 — 사용자가 *공존 OK* 라고 판단할 수 있다. hook 은 정상 설치.
- `nerv doctor` 가 항목으로 보고 (충돌 강도 1–3 등급).
- 위 URL 페이지에서 도구별 권장 충돌 회피 설정 (예: zsh-autosuggestions 의 `ZSH_AUTOSUGGEST_USE_ASYNC=1` 비활성, Nerv 의 `bindkey` 우선순위 등) 안내.

**위젯 등록 정책**:

- Nerv 의 ZLE widget 이름은 `__nerv_complete` (이중 언더스코어 prefix). 충돌 가능성 최소화.
- 키 바인딩은 v1.0 에서 `Tab` 만 사용, 다른 키는 권장 — 그러나 사용자가 disable 가능 (`config.toml`).
- **Tab 은 뺏지 않고 넘겨받는다.** nerv 는 매 프롬프트마다 Tab 을 다시 잡는데, 잡기 전에 그 키에
  있던 위젯을 기억한다 (`__nerv_take_tab` → `__NERV_TAB_PREV`, 기본 `expand-or-complete`).
  팝업이 있으면 Tab 은 nerv 것이고, nerv 가 낼 행이 없으면 기억해 둔 위젯이 그대로 돈다 —
  fzf-tab·zsh-autocomplete 가 한 번 바인딩하고 영영 키를 잃던 것을 막는다. 늦게 로드되는
  플러그인(zinit turbo, zsh-defer)은 그 다음 프롬프트부터 폴백이 된다.
  그 플러그인이 nerv 위젯을 *자기* 폴백으로 잡아 둔 경우(nerv 뒤에 로드) 키가 둘 사이를 끝없이
  오가지 않도록, 넘겨준 키가 되돌아오면 `expand-or-complete` 로 끝낸다 (`__NERV_IN_TAB`).
  검증 = `scripts/e2e-zle-tabowner.py`.
- zsh 자체 완성 폴백(spec 없는 명령의 팝업 행)을 끈 상태(`NERV_COMPSYS=0`)는 `nerv doctor` 의
  `shell completion` 행에 드러난다 — 기본(켜짐)일 때는 행이 없다.

**테스트**:

```
GIVEN: zsh-autosuggestions 가 oh-my-zsh 플러그인으로 활성
WHEN: eval "$(nerv init zsh)"
THEN:
  - stderr 충돌 안내 1줄
  - 마커 블록은 정상 추가
  - 다음 키 입력 시 양쪽 모두 동작 (Nerv 추천 + 자동제안 ghost text)
  - 충돌 경고 후 5초 디바운스 → 같은 세션에서 재출력 X
```

---

### 3.5 E5 — spec 버전 불일치 ✅ 구현 완료 (2026-06-07)

> 구현: `nerv-engine::manifest` (`SUPPORTED_SCHEMA_VERSION=3`, `check_schema`). build-specs 가 `manifest.json` 작성 → daemon 부팅 시 비교, mismatch면 `error!` 로그 + Complete 전체 `Empty{reason}` → CLI bridge exit 3 → ZLE 회색 1줄 + `nerv doctor` red row. **missing manifest 는 관대** (pre-manifest 설치 호환). 테스트: manifest 5 unit + `schema_mismatch_disables_completion` e2e.
>
> `nerv _complete` 의 exit code: 0 = 행 있음/없음 · 3 = E5 schema mismatch · **4 = 행 있음 + 친 토큰이 이미 후보 이름** (에러 아님 — 위젯이 sentinel 을 기본 선택, first-5-min §0.9) · **7 = 행 없음 + spec 로딩 중** (에러 아님 — 위젯이 `…loading` 1줄, 아래 §3.5b) · 그 외 = 데몬 없음(E1).

**감지**:

- 데몬 시작 시 `~/Library/Caches/nerv/specs/manifest.json` 의 `schema_version` (현재 `3`) 과 데몬 빌드의 supported schema 비교.
  v3 = 큰 spec 분할 (`<stem>/<sub>.json[.gz]` + 루트의 `external` stub, spec-conversion-policy §6.3). v2 데몬이 v3 캐시를 읽으면 `aws iam ` 이 빈 서브커맨드로 완성되므로 — 조용한 오답이라 — 게이트가 막는다.
- 사용자가 수동으로 `~/Library/Caches/nerv/specs/` 를 다른 버전 nerv 의 것으로 바꿔치기한 경우 발생.
- **다만 사용자 캐시가 mismatch 면 해석 체인이 그 층을 건너뛰고 번들로 간다** (`paths::resolve_specs_dir`).
  캐시는 번들을 이기므로, 안 건너뛰면 `build-specs` 를 한 번이라도 돌린 사용자는 스키마 bump 마다
  완성이 통째로 죽는다 (실측: 0.1.13 → 0.1.14 의 v2 → v3). 건너뛴 사실은 doctor 의
  `stale spec cache` 회색 행이 알리고(삭제 명령 포함), E5 는 **읽는 디렉터리가 실제로 어긋날 때만** 뜬다.
  `NERV_SPECS_DIR` 이 있으면 건너뛰지 않는다 — 명시 선택은 되묻지 않는다.
- E5 힌트는 `brew reinstall` 이 아니라 **어긋난 디렉터리 이름**을 댄다. 재설치는 번들을 갈아끼우는데,
  읽히는 것이 번들이 아닐 수 있다 (그 오안내가 0.1.14 에서 실제로 나왔다).

**사용자 화면** (stderr, 데몬 로그):

```
[nerv] spec schema mismatch — daemon expects v3, found v2. Run: nerv doctor. Autocomplete disabled until resolved.
```

추가로 ZLE 가 첫 키 입력 시 회색 1줄:

```
[nerv] spec mismatch — run: nerv doctor
```

**규칙**:

- 자동완성 전체 비활성 (단일 spec 비활성 vs 시스템 전체 비활성의 차이).
- `nerv doctor` 가 차단 사유로 표시 (붉은색).
- 데몬은 살아 있되 추천 응답 빈 배열.

**테스트**:

```
GIVEN: manifest.json 의 schema_version 을 손으로 1 로 변경
WHEN: nerv start && zsh 세션에서 git ⎵
THEN:
  - 자동완성 0개
  - stderr / log 위 메시지
  - ZLE 회색 1줄 1회
  - nerv doctor 가 "spec schema mismatch" 항목 표시 (red)
```

---

### 3.5b — cold 첫 키 `…loading` (에러 아님 — 정상)

큰 spec (`aws` 7.4MB) 의 첫 키는 백그라운드 파스가 끝나기 전이라 행이 없다.
빈 화면이 "고장"으로 보이는 것을 막기 위해, 로딩 중 empty 는 settled miss 와 다른
reason + exit code 로 답한다. E1/E5 와 달리 조치도 latch 도 없다 — 다음 키에 행이 온다.

**감지**:

- `complete_in` 의 lookup miss + `SpecRegistry::is_loading(binary)` (파스 또는 `--help` derivation in flight).
- reason 은 `loading:spec` (쓴 spec 파싱 중) / `loading:derived` (`--help` 유도 중).
  `NO_SPEC_REASON_PREFIX` (`no spec for …`) 로 시작하지 않으므로 miss tally 가 절대 잡지 않는다
  (데몬의 `is_loading` 가드와 이중 보장). `loading:generator` 는 예약 — 비동기 generator 경로용, producer 없음.
- wire 필드 추가 없음: `complete_output` 이 loading empty 를 exit **7** (`EXIT_SPEC_LOADING`) 로 내보낸다.
  소켓·fork 두 경로 모두 코드로만 전달된다.

**사용자 화면** (입력 라인 *아래* 회색 1줄, E1/E5 와 같은 채널):

```
…loading
```

**규칙**:

- 매 로딩 키마다 표시 (E1/E5 의 세션 1회 latch 없음 — transient 상태라서).
- 채널은 `zle -M` 이다. `zle -R` 상태줄은 위젯이 끝나는 순간 zle 이 지우므로 힌트가 화면에
  남지 않는다 (E1/E5 와 다른 점 — 그쪽은 세션 1회 깜빡임으로 충분하다고 본 채널).
- 행이 오거나 settled empty 가 오면 즉시 해소 (`__nerv_clear_loading` → `zle -M ""`).
- **spec 이 아예 없는 명령은 기다리지 않는다**: `loading:derived` 이고 위젯이 zsh 완성 폴백을
  쓸 수 있으면(`--compsys`) exit 7 이 아니라 5 — `--help` 파생이 도는 동안에도 셸 자체 완성이
  바로 뜬다. 폴백이 없을 때만 `…loading`.
- 로딩 중 응답에는 history 행을 붙이지 않는다 — 붙이면 행 있는 응답이 되어 힌트 대신
  팝업이 뜨고 Enter 가 그 history 단어를 삽입한다.
- Enter·새 프롬프트 시 잔상 제거 (`__NERV_LOADING_SHOWN` 플래그 가드).
- history ghost 는 그대로 유지 (E1/E5 와 동일 — 엔진과 무관한 가치는 잃지 않는다).
- 80자·회색·영문 (§4 톤).

**테스트**:

```
GIVEN: inflight 에 이름을 넣은 registry (unit) — 실 cold 파스 재현 대신
WHEN: `zpeh x` 완성 요청
THEN:
  - 행 0개 + reason `loading:derived` + 교정 행 없음
  - `no_spec_binary(reason)` = None (tally 미집계)
  - `complete_output` code = 7
----
e2e (`scripts/e2e-zle-midline.py` case A): 파싱이 sync window 를 넘는 큰 spec
THEN: 첫 키 뒤 화면에 `…loading` 이 남아 있고, 다음 키에 행이 오면 사라진다
```

---

## 3.6 `nerv doctor` 자동 실행 트리거 ★ 신설

§1 원칙 1번 ("자동 감지 우선") 을 보장하는 마지막 장치 — 사용자가 `nerv doctor` 를 *직접 입력하지 않아도* 다음 시점에 자동으로 진단이 1회 실행되어 문제 발견 시 1줄 요약을 출력한다.

| 자동 실행 시점 | 표시 정책 |
|----------------|----------|
| `nerv start` 직후 | 데몬 시작이 성공해도 자동 진단 1회. 결과는 다음 §3.6.1 형식 |
| 데몬 첫 IPC 응답 직전 | ZLE 첫 키 입력 시점에 데몬이 lazy 진단 1회 (E2/E5 대비) |
| `brew upgrade nerv` 후 첫 zsh 세션 | 마커 블록의 `Version` 메타가 변경됐음을 감지하면 첫 prompt 직전 1회 |

### 3.6.1 출력 정책

진단 결과 *모든 항목 OK* → **아무 것도 출력하지 않음** (조용한 성공).

진단 결과 1개 이상 warning/error → 입력 라인 *위* 회색 1줄 (예시):

```
[nerv] doctor: 1 warning, 0 errors — run: nerv doctor
```

### 3.6.2 spec age 안내 (soft notice)

내장된 spec 의 빌드 일자가 **30일 이상 경과** 한 경우 `nerv doctor` 가 항목으로 표시:

```
  ℹ specs               built 47 days ago
                        → run: brew upgrade nerv  (선택)
```

- 강제 X — `info` 등급 (회색 ℹ 아이콘).
- exit code 영향 X (성공으로 카운트).
- 본 항목은 *자동 실행* 시 1줄 요약에 포함되지 *않는다* (소음 방지).

### 3.6.3 spec misses 안내 (soft notice)

데몬은 완성이 "spec 없음" 으로 비어 반환될 때마다 그 명령 이름을
`~/Library/Caches/nerv/misses.tsv` 에 로컬 집계한다. 기록이 있으면 `nerv doctor` 가
가장 많이 빈 명령 최대 5개를 한 줄로 표시:

```
  ✓ spec misses         zeph 12 (derived), aic2 9, aicommit2 4
                        → run: curl -fsSL --create-dirs https://raw.githubusercontent.com/nerv-sh/nerv/main/examples/specs/claude.json -o '/Users/you/.config/nerv/specs/aic2.json' — then edit it
```

- **`(derived)`**: 그 이름은 집계 뒤에 `--help` 파생 spec (§3.6.4) 이 생겼다 — 횟수는 과거 기록이고,
  overlay 는 파생 결과를 손으로 다듬고 싶을 때만 쓸 대상이다.
- **힌트는 바로 실행할 수 있는 한 줄**이다: 아직 아무 spec 도 없는 첫 이름에 대해, 예제 overlay
  spec 을 그 이름으로 받아 두는 명령. 예제는 저장소에만 있고 설치 패키지에는 없어서 URL 로 받는다
  (`nerv` 자체는 네트워크를 쓰지 않는다 — 명령을 보여 줄 뿐). 전부 파생으로 덮였으면 파생 디렉터리에서
  복사하라는 안내로 바뀐다. 새 CLI 명령·플래그는 없다 (PLAN §9 동결).

- **실행할 수 있는 명령만 센다**: 명령 단어가 데몬의 `$PATH` 에 있는 실행 파일일 때만 집계한다.
  붙여 넣은 코드(`const x = …`)나 난타(`asdasd`)도 명령 단어로 들어오지만 spec 이 빠진 게
  아니다 (실측 2026-10-07: 상위 행이 `const 117`, `asdasd 12`, `sZdas 8`). 판정은 miss 가
  확정될 때 디스크에 한 번 묻는다 — 이름 캐시가 꺼져 있어도(`NERV_PATH_SCAN=0`) 같다.
  **철자는 대소문자까지 같아야 한다** (2026-11-13): APFS 기본 볼륨은 대소문자를 안 가려
  `/usr/bin/What` 이 `/usr/bin/what` 으로 열리고, 붙여 넣은 영어 문장의 첫 단어가 실행
  파일로 통과했다 (실측: 필터 도입 뒤인 2026-10-31 기록 `What 31` 이 doctor 1위). stat 이
  맞은 뒤에만 디렉터리 목록에서 정확한 이름을 확인한다 (`paths::on_path_in`). doctor 도
  같은 판정으로 읽으므로 이미 쌓인 `What` 행은 표시에서 빠진다.
- **로컬 전용**: 파일은 캐시 디렉터리 안에만 존재하고 어디로도 전송되지 않는다
  (PLAN §4 비목표 = 텔레메트리). `nerv uninstall` 이 캐시와 함께 삭제
  (uninstall-spec §2 행 5). 테스트/벤치 격리는 `NERV_MISSES_FILE=-`.
- **쓰기 정책**: 집계는 in-memory 이고 디스크 쓰기는 **5초에 한 번**으로 throttle
  (`MIN_FLUSH_INTERVAL`) — 매 키입력마다 전량 재기록하면 위젯이 기다리는 완성 응답 안에서
  파일 쓰기가 반복된다. 마지막 창의 집계는 데몬 graceful shutdown (SIGTERM) 이
  강제 flush 해서 보존한다. 쓰기는 temp+rename **원자적** — `nerv doctor` 가 다른
  프로세스에서 같은 파일을 읽으므로 잘린 파일을 보면 안 된다.
- 기록이 0건이면 **행 자체가 없다** (신규 설치 출력 불변).
- `ok` 등급 — exit code 영향 X. 사용자가 overlay spec (spec-conversion-policy §6.1)
  을 쓸 대상을 고르는 신호지 결함이 아니다.
- 이름은 래퍼를 벗긴 실제 명령이다 (`sudo foo` → `foo`) — 엔진이 이미
  wrapped command 를 해석한 뒤의 이름을 reason 에 싣는다.
- **확정된 miss 만 센다.** cold stem 의 첫 키는 파싱·파생(§3.6.4)이 백그라운드에서
  도는 동안 빈 응답을 내는데, 그건 miss 가 아니다 — 다음 키에 완성이 뜬다. 데몬은
  `SpecRegistry::is_loading` 이 false 일 때만 기록한다. 명령 이름을 치는 중인
  부분 입력 (`ze`, `zep`) 은 애초에 lookup 을 안 하므로 집계에 안 들어간다.
- **교정된 오타는 miss 가 아니다.** 공백 뒤 명령 단어가 PATH·spec stem·frecency 어디에도
  없고 가까운 이름이 있으면 (`zpeh li`) 엔진이 `did you mean zeph` 행을 돌려준다
  (first-5-min §0.9). 응답이 비어 있지 않으므로 집계되지 않는다. 가까운 이름이 없는
  단어(`nosuchbin`)와 spec 없는 실제 바이너리(PATH 에 있음)는 그대로 센다 — 후자가
  overlay spec 을 쓸 진짜 대상이다. 도입 전(v0.1.11 이하)에 쌓인 오타 행은 자동 정리하지
  않는다 (`rm ~/Library/Caches/nerv/misses.tsv`). **두 글자 단어는 한 모양만 교정한다**
  (2026-11-13): 사용자가 실행한 적 있는(frecency) 이름에서 마지막 글자가 빠진 경우
  (`gi status` → `git`, 실측 `gi 13`). spec stem·PATH 는 후보가 아니고, 그런 이름이
  둘 이상이면(`git`·`gix`) 교정하지 않는다 — 두 글자에선 거의 모든 이름이 편집 1회
  거리라 일반 거리 규칙은 오탐이 된다 (`complete::dropped_last_letter`).
- **PATH 목록이 최신이 아니면 교정하지 않는다.** 데몬 부팅 직후 첫 PATH 스캔이 끝나기
  전이나 PATH 디렉터리가 바뀐 뒤 재스캔이 끝나기 전에는, 목록에 없는 단어가 방금 설치한
  실제 명령일 수 있다 (`pnpm` 을 `npm` 오타로 읽던 경우). 그 동안 `did you mean` 행은
  나오지 않고, 스캔이 끝난 다음 키부터 정상으로 돌아온다 (`CommandNames::path_pending`).
- **스큐가 남긴 shell 이름 행은 프루닝된다 — v1.8.** 버전 스큐(§3.6.7) 기간의 데몬은
  shell 함수·alias 이름 소스가 없어, shell 이 실제로 완성하는 단어(`p10k`)가 miss 로
  집계될 수 있다. 등록된 shell 이름을 아는 새 데몬이 그런 행을 지운다 — shell 이 스스로
  완성하는 이름에 overlay spec 조언은 항상 오답이다. 판정 소스는 데몬이 넘기는 등록
  이름 집합이고, 실행 시점은 **shell 이름 등록** 한 곳이다 — 판정 소스가 그 요청으로
  들어오므로 그보다 이른 시점에는 지울 근거가 없다. 등록은 메모리 전용이라 재시작마다
  사라지고, shell 은 데몬 pid 가 바뀔 때마다 다시 등록한다 — 등록마다 프루닝이 돈다. PATH 에 실재하는 spec
  없는 바이너리 행은 진짜 overlay 대상이라 건드리지 않고, 재작성은 같은 temp+rename
  원자 경로를 쓴다.

### 3.6.3b storage 행

`frecency.tsv`·`misses.tsv` 에 기록이 있으면 `nerv doctor` 가 행 수와 상한을 한 줄로 보인다
(`history` 행은 `N commands (cap 100000)`):

```
  ✓ storage             frecency 518/2000, misses 24/200
                        → full ones drop their least used rows; to empty one: nerv stop, delete it from ~/Library/Caches/nerv, nerv start
```

- 항상 OK 등급 — 가득 차도 고장이 아니다 (각자 스스로 비운다). 둘 다 0건이면 행 없음.
- 비우는 명령은 없다 (CLI 표면 동결). 경로 = 수동 삭제 + 재시작. 세 저장소의 상한 표 =
  `history-suggestions.md` §2.

### 3.6.4 derived specs 안내 (soft notice)

파생 spec (spec-conversion-policy §6.2) 이 하나라도 있으면 `nerv doctor` 가 표시:

```
  ✓ derived specs        3 in ~/Library/Caches/nerv/derived
```

- 하나도 없으면 **행 자체가 없다** (신규 설치 출력 불변).
- 파생 파일이 깨졌으면 그 행만 red + `delete that file in <dir>` — `specs` 행은
  green 을 유지한다. overlay 행과 같은 원칙: 남의 문제로 "reinstall" 을 안내하지 않는다.
  파생본은 nerv 가 스스로 만든 것이므로 조치는 **삭제** (다음 lookup 이 다시 만든다).
- `nerv doctor` 와 `nerv spec list` 는 파생 층을 **읽기만** 한다 — 진단 명령이 사용자
  명령을 실행하는 일은 없다 (파생은 데몬의 lookup 경로에서만 일어난다).
- `nerv spec list` 는 파생 행에 `+`, overlay 행에 `*` 를 붙이고 실제로 쓰인 층의
  범례만 출력한다.
- 사용자가 `nerv doctor` 를 직접 실행했을 때만 표시.

### 3.6.5 디바운스

- `nerv start` 직후 자동 진단은 세션당 1회 만 — 이후 키 입력에 영향 X.
- 같은 zsh 세션에서 데몬 재시작이 있어도 추가 표시 억제 (24시간).
- `brew upgrade` 감지 후 진단은 *1회 한정*, 마커 블록 메타 갱신 후 silent.

### 3.6.6 비목표

- 백그라운드에서 주기적으로 자동 실행하는 daemon timer X.
- 네트워크 호출 (latest version 확인 등) X. spec age 는 빌드 메타 (`manifest.json` 의 build_date) 만 비교.
- 사용자 모르게 자동 수정 (auto-fix) X.

### 3.6.7 데몬/CLI 버전 스큐 (warning) — v1.7

실행 중 데몬의 버전이 CLI 버전과 다르면 `nerv doctor` 가 warning 행 1개를 표시:

```
  ! daemon               nervd 0.1.6 running (pid 1437) but CLI is 0.1.15
                        → run: nerv stop && nerv start
```

- **왜 잡는가**: `brew upgrade` 는 바이너리만 갈아끼운다 — 이미 떠 있는 데몬은
  구버전 프로세스로 남는다 (실측: 0.1.6 데몬이 0.1.15 CLI 를 상대하는데 doctor 는
  초록). 스크우 기간엔 최신 엔진의 수정 (예: v1.5 오타 필터) 이 사용자에게 도달하지
  않고, 그 동안 쌓인 miss 집계는 오답이다 (§3.6.3 프루닝 조항).
- 판정 소스는 pong 의 `version` 필드다. 필드가 없는 응답에는 **경고하지 않는다** —
  기존 `✓ daemon` 행 그대로. doctor 가 조용히 넘어가는 유일한 자리.
- 버전이 같으면 **경고 행이 없다** — `✓ daemon` 행만, 신규 설치 출력 불변.
- 자동 재기동은 하지 않는다 (§3.6.6 / README "Privacy, and what Nerv will never do"). 조치는
  사용자가 명령을 실행하는 것.

---

## 4. 메시지 톤 가이드

- **언어**: 영어 (CLI 표준, 국제 사용자 대상). 한글 번역은 v1.x 검토.
- **포맷**: `[nerv] <문제>` — `<조치>`. 한 줄. 80자 이하 우선.
- **추측 금지**: "may be"/"might" 표현 사용 안 함. 확정된 진단만 표시.
- **이모지/색**: 회색만 사용 (ANSI `\033[2;37m`). 빨강/노랑은 `nerv doctor` 출력에만.
- **사과/완곡어구 금지**: "Sorry"/"Oops" 사용 안 함. 사실만.

---

## 5. `nerv doctor` 출력 통합

`nerv doctor` 는 위 5종 모두를 자동 점검 + 추가 항목 (§5.1) 포함.

**출력 예시**:

```
nerv doctor

  ✓ zsh version          5.9 (>= 5.8)
  ✓ shell hook           ~/.zshrc 마커 블록 1개 (멱등 OK)
  ✓ daemon               nervd running (pid 12345, uptime 2h)
  ✓ spec schema          v3 (matches daemon)
  ℹ specs                built 47 days ago
                         → run: brew upgrade nerv  (선택)
  ⚠ widget conflicts     zsh-autosuggestions detected
                         → see https://nerv.sh/docs/conflicts
  ✗ spec health          1/50 disabled: docker (corrupt JSON, line 142)
                         → run: brew reinstall nerv

Result: 4 OK, 1 info, 1 warning, 1 error
```

**exit code**:

- `0` — 모두 OK 또는 경고만.
- `1` — 1개 이상의 error (`✗`).

### 5.1 doctor 가 추가로 점검하는 항목

- `~/.zshrc` 가 읽기 전용 / 심링크 / 마커 블록 누락
- nervd PID 파일은 있으나 프로세스 부재 (좀비 PID)
- 디스크 잔여 공간 < 100MB (캐시 쓰기 실패 위험)
- Homebrew 의 `nerv` formula 와 실제 바이너리 버전 불일치

각 항목은 본 §2 표에 추가 등재 없이 doctor 전용. 자동 표시 없음.

**v0.6 구현 매핑**: 위 점검 항목들은 `crates/nerv-cli` 의 `cmd_doctor()` 가
직접 수집·필터링 + 포맷팅. `crates/nerv-diag` (upstream fig_diagnostic
흡수분)는 doctor 에 배선된 적이 없어 제거됨. Q 의 chat/auth/telemetry 진단 항목은 흡수 시 strip (CLAUDE.md
§4 invariant 의 strip 의존 0 행 참조).

---

## 6. 로깅 정책

| 레벨 | 어디로 | 예시 |
|------|--------|------|
| ERROR | `~/Library/Logs/nerv/nervd.log` + stderr | E2 spec corrupt, E5 schema mismatch |
| WARN | `~/Library/Logs/nerv/nervd.log` | E4 widget conflict (한 번 기록 후 디바운스) |
| INFO | log 만 | 데몬 기동/종료, spec 로드 시간 |
| DEBUG | log 만 (`NERV_LOG=debug` 시) | IPC 메시지, parser 단계별 |

로그 회전: 10MB × 3 파일 (`.log`, `.log.1`, `.log.2`).

PII / 사용자 입력 내용은 *기록하지 않음*. 토큰화된 위치 (서브커맨드/플래그/인자) 만.

---

## 7. 구현 체크리스트 (M1 7주차 정합)

- [ ] E1: ZLE widget 의 connect 실패 처리 + 5초 디바운스 + 1회 표시
- [ ] E2: spec lazy load + per-spec disable + nerv doctor 보고
- [ ] E3: `nerv init zsh` 의 `$ZSH_VERSION` 분기 + `exit 0` + stderr
- [ ] E4: 알려진 라이벌 도구 휴리스틱(구현 4종: 충돌 3 + 참고표시 1) + URL 안내 + 디바운스
- [ ] E5: manifest schema 버전 검사 + 전역 비활성 + 회색 hint
- [ ] doctor: 위 5종 + 추가 4종 + spec age (info) 통합 출력 + exit code 규약
- [ ] doctor 자동 실행 트리거 3종 (§3.6) — `nerv start` 직후 / 첫 IPC / `brew upgrade` 후
- [ ] 자동 실행 디바운스 (세션 1회, 24시간 억제)
- [ ] 로그 회전 + PII 미기록 + 디버그 모드
- [ ] e2e: 위 케이스별 테스트 5종 + 자동 실행 테스트 3종 + 통합 테스트 1종

---

*문서 v1.1 — PLAN.md §5.5 의 정밀 명세. v1.0 → v1.1 변경: §3.6 doctor 자동 실행 트리거 신설, spec age soft notice 추가, E2 의 잔존 `nerv spec update` 참조 제거 (PLAN GO 조건 ①). 변경 트리거: 새 라이벌 도구 출현, schema v3 도입, doctor 추가 항목 합의 시.*
*v1.3 — PLAN.md v0.6 정합. v1.1 → v1.3 변경: spec 디렉터리 경로 `specs-prebuilt/` → `~/Library/Caches/nerv/specs/` (PRD §8 정합), E2 감지 수단에 `nerv-engine::spec_loader` (loadSpec.ts 포팅) 명시, §5.1 에 v0.6 구현 매핑 추가 (nerv-diag 흡수 활용 + cmd_doctor 필터링). 5종 카탈로그 / 메시지 톤 / exit code 규약 모두 무변경. 변경 트리거: figterm path 의 신규 에러 클래스 발견, rquickjs Tier C 실행 실패 시나리오 정의 시 (E6 후보).*
*v1.4 — 롱테일 spec 커버리지 정합 (2026-09-05). v1.3 → v1.4 변경: §3.6.3 `spec misses` 신설 (데몬의 로컬 miss 집계 `misses.tsv` — throttle 5s, temp+rename, 확정된 miss 만, 텔레메트리 아님), §3.6.4 `derived specs` 신설 (`--help` 파생 spec 행 + 파손 시 "delete that file" 안내, doctor/spec list 는 읽기 전용), 기존 §3.6.3 디바운스 / §3.6.4 비목표 를 §3.6.5 / §3.6.6 으로 재번호. 5종 카탈로그 / 메시지 톤 / exit code 규약 무변경. 변경 트리거: 파생 spec 파싱 실패 클래스가 사용자 가시 에러로 승격될 때 (E6 후보), miss 집계에 명령별 조치 hint 추가 시.*
*v1.5 — 공백 뒤 명령 이름 교정 (2026-09-17). v1.4 → v1.5 변경: §3.6.3 에 교정된 오타 비집계 조항 추가 (실측: v0.1.11 `misses.tsv` 24행 전부 오타). 5종 카탈로그 / 메시지 톤 / exit code 규약 무변경.*
*v1.6 — `_complete` exit 4 (행 + 토큰 완성, 에러 아님) 명시 (2026-09-17). 5종 카탈로그 무변경.*
*v1.7 — §3.6.7 데몬/CLI 버전 스큐 경고 신설 (2026-09-21). 실행 중 데몬 pong 의 `version` ≠ CLI 면 warning 행 1개 + `nerv stop && nerv start` 조치. version 필드 없는 pong 은 무경고, 같은 버전은 행 없음 (신규 설치 출력 불변). 5종 카탈로그 / 메시지 톤 / exit code 규약 무변경.*
*v1.8 — §3.6.3 shell 이름 행 프루닝 조항 신설 (2026-09-21). 등록된 shell 함수·alias 이름을 아는 데몬이 스큐 기간에 쌓인 해당 miss 행을 shell 이름 등록 시점에 원자 재작성으로 정리한다. 판정 소스가 등록 요청으로 들어오므로 트리거는 그 한 곳, PATH 실재 바이너리 행은 보존. 5종 카탈로그 / 메시지 톤 / exit code 규약 무변경.*
*v1.9 — §5.1 구현 매핑 정정: `nerv-diag` 미사용 확인·크레이트 제거, doctor 는 `cmd_doctor()` 자족으로 명시. 5종 카탈로그 / 메시지 톤 / exit code 규약 무변경.*
*v1.9 — §3.6.3b storage 행 신설 (2026-10-08): frecency·misses 행 수/상한 + 수동 비우기 경로. `history` 행에 상한 표기.*
*v1.10 — §3.6.3 miss 집계·교정 보강 (2026-11-13): PATH 실행 파일 판정은 대소문자까지 정확 일치(APFS 가 `What` 을 `what` 으로 열던 것), 두 글자 명령 단어는 frecency 이름의 마지막 글자 누락만 교정. 5종 카탈로그 / 메시지 톤 / exit code 규약 무변경.*
