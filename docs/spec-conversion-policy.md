# Spec Conversion Policy — `withfig/autocomplete` TS → JSON

> **Status**: 인수 기준 (글이 코드보다 먼저). PLAN.md v0.6 §5.7 + M0-9 + (신규) §0.2 정합.
> **목적**: TS 기반 Fig spec 을 v1.0 의 *런타임 JS 엔진 없는* 정적 JSON 으로 변환할 때의 정책을 확정한다. 무엇을 받고, 무엇을 자르고, 어디에 알리는가.
> **v0.6 핵심 전환**: v0.5 의 자작 `build/spec-transpile/` (swc_core 골격) 폐기 → upstream `aws/amazon-q-developer-cli-autocomplete` 의 `packages/autocomplete-parser/src/loadSpec.ts` 를 `crates/nerv-engine/src/spec_loader.rs` 로 1:1 포팅 (M0-6). Tier 정책 (A/B/C) + classifier 알고리즘 (§2) 은 그대로 유지. Tier C 회복은 v1.0 외 — **M1 rquickjs opt-in** (§4.4 신설).

---

## 1. 배경

`withfig/autocomplete` 는 600+ CLI 의 spec 을 TypeScript 로 제공한다 (MIT). 각 spec 의 형태:

```ts
const completionSpec: Fig.Spec = {
  name: "git",
  subcommands: [
    { name: "checkout", args: { name: "branch", generators: gitGenerators.branches } },
    { name: "commit", options: [ { name: ["-m", "--message"], args: { name: "msg" } } ] },
    // ...
  ],
};
```

**문제**: `generators` 필드는 *실행 시점* 에 자식 프로세스 (예: `git branch --list`) 를 호출해 후보를 가져오는 코드. 정적 추출 불가.

**v1.0 결정**: 정적으로 추출 가능한 부분 (서브커맨드 / 플래그) 은 JSON 으로 직렬화. 동적 generator 는 **런타임에 실행** — Tier B (정적 shell command, 예 `git branch --list`) 는 엔진이 직접 spawn (800ms timeout — 넘으면 process group 째 kill + TTL 5s/60s adaptive + 50ms sync window + stale-while-revalidate, LRU 64 cache), well-known Tier C (kubectl/docker/aws/npm scripts/filepaths) 는 signature recognizer 로 Rust-native 회복. closure-only tail 은 `--features quickjs` 게이트 (출시 바이너리 동봉) — 같은 비동기 캐시 경로(`cached_arm`)로 돌고, 입력 중 토큰이 한 글자 길어지면 직전 토큰의 결과를 바로 보여 준다.

> **갱신 (v1.4)**: 초기 v0.5.1 설계는 동적 인자를 manifest `limited_args` 로 *마킹* 만 하고 사용자에겐 §5.1 "직접 입력하세요" 힌트를 띄울 계획이었다. M1 에서 Tier B 직접 실행 + recognizer 회복이 동적완성을 실제로 작동시키면서 이 마킹/힌트 메커니즘 (`limited_args` / `Response::DynamicHint` / `LimitedArg`) 은 **폐기 + 코드 삭제** 됐다. 아래 본문의 `limited_args` / §5.1 힌트 언급은 역사적 설계 기록 — 현 manifest 스키마 v2 에는 `limited_args` 필드가 없다.

---

## 2. 변환 분류 (Tier)

각 spec 은 변환 결과에 따라 3등급으로 분류.

### Tier A — 완전 정적 (Full)

- 서브커맨드, 옵션/플래그, 옵션 인자 placeholder 까지 *모두* 정적 추출 가능.
- generator 자체가 없거나, 정적 enum (예: `["yes", "no"]`) 뿐.
- 예상 후보 풀 (50개 중): `brew`, `cargo`, `make`, `tar`, `zip`, `curl`, `wget`, `jq`, `yq`, `bat`, `eza`, `ssh-keygen`, `terraform` (일부), …

**처리**: `specs-prebuilt/<name>.json` 에 `"tier": "A"`. v1.0 에서 *제한 없는* 자동완성.

### Tier B — 부분 정적 (Limited)

- 서브커맨드 + 플래그는 정적 추출 가능.
- 일부 인자가 동적 generator (`git checkout <branch>`, `kubectl -n <namespace>`, `docker run <image>:<tag>` 등).
- 예상 후보 풀 (50개 중): `git`, `docker`, `kubectl`, `npm`, `yarn`, `gh`, `aws`, `gcloud`, `helm`, `ansible`, …

**처리**:

- `"tier": "B"` + `"limited_args": [{"path": "checkout/<arg>", "reason": "dynamic-branch-list"}, …]`
- 사용자가 동적 인자 위치에 도달하면 §5.1 힌트.
- `nerv spec list` 에서 `git (limited)` 표시.

### Tier C — 변환 불가 (Excluded)

- spec 의 구조 자체가 정적 추출 어려움 (예: 스펙 전체가 `(context) => {...}` 함수).
- 또는 변환 후 JSON 크기가 비합리적 (>5MB 단일 spec) — 메모리 / 로드 시간 압박.

**처리**:

- `specs-prebuilt/` 에 *포함하지 않음*.
- 빌드 로그에 `[skip] <name>: tier C — <reason>`.
- 50개 후보 풀에서 *대체 후보* 로 교체. 교체 결정은 다음 §3.

### 분류 알고리즘 (개념)

```
def classify(spec):
    if not parse_succeeded(spec):
        return "C", "parse-fail"
    if has_dynamic_root(spec):  # spec = (ctx) => {...}
        return "C", "dynamic-root"
    static_part = strip_generators(spec)
    if size(static_part) > 5_000_000:
        return "C", "size"
    if any_dynamic_args(spec):
        return "B", list_limited_args(spec)
    return "A", None
```

---

## 3. 50개 후보 풀 운용

PLAN.md §4 의 50개 후보 풀은 **목표** 가 아니라 *우선순위 큐*. 변환 가능성에 따라 자동 조정.

### 3.1 M0-2 검증 (3개 spec)

`git`, `docker`, `kubectl` — 모두 Tier B 예상.

M0-2 산출물:

- 3개 spec 의 분류 결과
- Tier B 의 `limited_args` 정확성 검증 (각 spec 에서 동적 인자 누락 / 오류 식별)
- 이 결과를 50개 풀에 **외삽** 하여 Tier 분포 추정 (예: A 20% / B 70% / C 10%)

### 3.2 50개 풀 → 실제 50개 spec 확정 (M1 0–6주차)

```
1. 모든 50개 후보를 Tier 분류.
2. Tier C 인 spec 개수 카운트.
3. Tier C 만큼 후보 풀에서 다음 우선순위 spec 으로 교체:
   대체 큐: [direnv, mise, asdf, just, bazel, buf, op, doppler, vault, k9s,
              tig, lazygit, glab, devbox, taskfile, gum, kustomize, ko, dive, ctop]
4. 최종 50개 스냅샷 = `specs-prebuilt/manifest.json` 의 spec 목록.
```

**6주차 중간 체크포인트** (PLAN §10 M1) 의 차단 요건 중 하나: *50개 중 80% 이상이 Tier A 또는 B*. 미달 시 v1.0 spec 30 축소 (최후 수단).

### 3.3 사용자 시점

- `nerv spec list` 출력 (TIER = 무거운 generator 기준 분류: A 정적 / B (limited) shell-command / C (M1) JS-closure; `*` overlay / `+` derived 표시):
  ```
  $ nerv spec list
  NAME               SUBS  OPTS  TIER
  git                  120    45  B (limited)
  docker                60    30  B (limited)
  kubectl               90    50  C (M1)
  brew                  40    20  A
  cargo                 25    15  A
  ...
  * = served from ~/.config/nerv/specs (user overlay)
  + = derived from --help, cached in ~/Library/Caches/nerv/derived
  ```

---

## 4. 빌드 파이프라인 (v0.6 재정의)

v0.5 의 자작 `build/spec-transpile/` (swc_core 골격) 은 **폐기** —
upstream Fig 가 검증한 `packages/autocomplete-parser/src/loadSpec.ts`
+ `packages/shell-parser/src/parser.ts` 를 Rust 로 1:1 포팅한
`crates/nerv-engine/src/spec_loader.rs` (M0-6) + `shell_parser.rs`
(M0-4) + `spec_parser.rs` (M0-5) 가 대체. 다음 모듈 구조:

```
crates/nerv-engine/
├─ src/
│  ├─ shell_parser.rs       # ← shell-parser/parser.ts (M0-4)
│  ├─ spec_parser.rs        # ← autocomplete-parser/parseArguments.ts (M0-5)
│  ├─ spec_loader.rs        # ← autocomplete-parser/loadSpec.ts (M0-6)
│  ├─ classifier.rs         # Tier 분류 (자작, 본 문서 §2 알고리즘)
│  ├─ ranker.rs             # 기존 보존 (prefix-only M0, fuzzy M1)
│  └─ paths.rs              # 기존 보존
└─ Cargo.toml

# 빌드타임 CLI (M0-6):
cargo run -p nerv-engine --bin build-specs -- \
    --input vendor/withfig-autocomplete/src/ \
    --output ~/Library/Caches/nerv/specs/
```

`build-specs` 바이너리는 `spec_loader::load_spec()` + `classifier::classify()`
+ `serde_json::to_writer_pretty()` 의 직선 조합.

### 4.1 단계

1. `vendor/withfig-autocomplete/src/<name>.ts` 입력.
2. `spec_loader::load_spec()` 가 TS 의 정적 식별자 / 객체 리터럴
   추출 (loadSpec.ts 포팅분의 path 해석 + AST 워크). 동적 generator
   클로저는 메타로만 표시 + 본문 무시.
3. `classifier::classify()` 가 Tier 결정 (§2 알고리즘 그대로).
4. Tier A/B → AST 의 정적 부분 직렬화 → JSON.
5. Tier C → 빌드 로그만, 출력 X (M1 rquickjs opt-in 도입 시 §4.4 회복).
6. 모든 Tier A/B JSON 의 SHA256 + 메타를 `manifest.json` 에 기록:

```json
{
  "schema_version": 2,
  "nerv_version": "1.0.0",
  "withfig_commit": "<pinned sha>",
  "specs": [
    {"name": "git", "tier": "B", "sha256": "<hex>"},
    {"name": "brew", "tier": "A", "sha256": "<hex>"}
  ]
}
```

> 스키마 v2 `SpecMeta` = `{name, tier, sha256}`. (v0.5.1 의 `limited_args` 필드는 폐기 — 위 §1 갱신 참조. 현재 `build-specs` 는 `specs: []` 로 쓰고, per-spec tier/sha256 채우기는 error-states §3.6.2 spec-age 진단과 함께 예약.)

### 4.2 결정성 (deterministic build)

같은 입력 → 같은 출력. 키 정렬, 공백 정규화, timestamp 미포함.

이유: 재현 가능한 빌드 → CI 회귀 검증 + 사용자 신뢰.

### 4.3 CI 통합

GitHub Actions 매트릭스:

```yaml
- run: cargo run -p nerv-engine --bin build-specs -- \
       --input vendor/withfig-autocomplete/src/ \
       --output target/specs-build/
- run: ./scripts/check-spec-regression.sh target/specs-build/
```

`check-spec-regression.sh` 가 검증:

- Tier 분포가 이전 릴리즈 대비 후퇴 없음 (B → C 또는 A → C 신규 발생 시 PR fail).
- `manifest.json` 의 50개 spec 모두 존재.
- 새 spec 의 SHA 가 변경되었으면 changelog 갱신 강제.

### 4.4 Tier C 회복 — rquickjs opt-in (M1, PRD §5.7) ★ 신설

v1.0 (M0–M1) 의 Tier C 는 *빌드 산출 0* — `generator.custom!(ctx)`
같은 클로저는 정적으로 추론 불가. PRD v0.6 §0.2 의 비목표 (deno_core
임베드) 정책상 V8/JIT 임베드는 금지.

**M1 동봉 경로**: `rquickjs` (~1MB, sandboxed, pure-C QuickJS 바인딩)
를 `crates/nerv-engine` 의 optional dep 으로 추가. `--features quickjs`
컴파일 플래그로 활성 — release 바이너리에 동봉. `~/.config/nerv/nerv.toml`
`[runtime]` 게이트는 존재하지 않는다 (`RawConfig` 는 `matching`·`derived` 섹션만 읽음).

활성 시 `nerv-engine::spec_runtime` 모듈 (M1 5-10주차 산출물) 이
Tier C 의 generator 함수를 QuickJS context 에 평가 → 결과 후보 반환.
호출 시점만 spin-up, idle 시 메모리 영점.

**비목표** (rquickjs opt-in 이 *하지 않는* 것):
- Tier C spec 의 빌드타임 JSON 변환 (런타임에만 평가).
- 네트워크 호출 / 파일 시스템 쓰기 (QuickJS context 권한 격리).
- Node.js / 웹 API (fetch, fs, process 등 미제공).
- Worker / async generator 의 완전한 호환 (best-effort).

성공 신호 — M1 dogfooding 결과로 Tier C 회복률 측정 후 v1.1 기본
활성화 검토.

### 4.5 Well-known gap fill (변환기 패스)

vendor spec 은 읽기 전용이다. 코퍼스가 빈 arg 로 두는 잘 알려진 구멍은
`tools/ts-to-json/convert.ts` 가 변환 직후 멱등 패스로 채운다. 이미
template / generator / suggestion 이 있는 arg 는 불변. 패스 목록:

| 패스 | 대상 | 소스 |
|------|------|------|
| `enrichK8sNamespaces` | kubectl/helm/… `-n/--namespace` | `kubectl get ns` template |
| `enrichGlobalOptions` | kubectl `--context/--cluster/--user/--kubeconfig`, docker `--context`, gcloud `--project/--configuration/--region/--zone`, aws `--region/--output` | template / `gcloud_config` native / 정적 suggestions |
| `enrichKnownArgGaps` | `git remote update/set-head/set-branches`, `git archive --remote`, `git push --repo`, `docker push/tag`, `docker image build` | `git remote` / `git branch` / `docker image ls` / folders |

`gcloud_config` 는 엔진 native generator (`complete/gcloud.rs`) — gcloud
Python 시작이 800ms 상한을 넘기므로 subprocess 를 쓰지 않는다. 변환
fixture 는 gitignore; CI 계약은 `bun test` + 엔진 단위 테스트.

---

## 5. Vendor 전략 (2개 upstream)

본 프로젝트는 **두 개의 git subtree** 로 upstream 코드를 흡수한다.
양쪽 모두 vendor 디렉터리 직접 편집 금지 (CLAUDE.md §4 + §8 함정).

### 5.0 두 upstream 의 역할 ★ 신설 (v1.3)

| upstream | 경로 | 라이선스 | 역할 | 핀 |
|----------|------|----------|------|---|
| `withfig/autocomplete` | `vendor/withfig-autocomplete/` | **ISC** (Hercules Labs Inc., Fig) | TS spec 1,484개 — 본 문서의 변환 대상 | `aef52acf…` (M0-9) |
| `aws/amazon-q-developer-cli-autocomplete` | `vendor/aws-autocomplete/` | **Apache-2.0 + MIT** dual (Amazon.com, Inc.) | Fig Rust 엔진 보존본 — `loadSpec.ts` / `parseArguments.ts` / `shell-parser/parser.ts` 의 포팅 원본 + `figterm` / `fig_ipc` / `fig_proto` / `fig_integrations` 등 흡수 crate 원본 | `b654a1be…` (M0-1, v0.6) |

본 문서 §5.1 / §5.2 / §5.3 은 **`withfig/autocomplete`** (spec 데이터)
에만 적용. `aws/amazon-q-developer-cli-autocomplete` (엔진 코드) 는
`PLAN.md v0.6 §8` 의 crate 인벤토리 + `CLAUDE.md §6` 의 저장소 구조
+ `NOTICE` 의 라이선스 명시로 거버넌스. 모니터링은 두 upstream 모두
`.github/workflows/upstream-monitor.yml` 의 matrix 가 매 2주 자동
점검 — 핀 이후 upstream commit 이 생길 때만 issue (dedup 라벨 `upstream:new-commits:{withfig,aws}`, §5.3).

### 5.1 Subtree 기준선

- `vendor/withfig-autocomplete/` 는 **git subtree** (단일 클론으로 빌드 가능).
- **현재 핀 (M0-9 결과)**: `aef52acff84c45edde61ae610cc2c964802b9a38`
  - vendor 크기: ~102 MB (1,484 TS spec)
  - 라이선스: ISC (Hercules Labs Inc., Fig) — v1.2 의 "MIT" 표기는 오류, package.json 확인 결과 ISC 가 정확 (NOTICE v0.6 정정)
  - subtree 추가 명령:
    ```
    git subtree add --prefix=vendor/withfig-autocomplete \
        https://github.com/withfig/autocomplete.git \
        aef52acff84c45edde61ae610cc2c964802b9a38 --squash
    ```
- 핀 변경은 별도 PR (`subtree update: <date> <commit>`) — 매 변경 시 §4.3 회귀 검증 필수.
- 모니터링: `.github/workflows/upstream-monitor.yml` 가 매 2주 (1·15일) 자동 점검.

### 5.2 패치 통합 정책

#### 5.2.A — 자체 spec 개선 (Nerv 측 발의)

- 자체 spec 개선이나 버그 수정은 *upstream 우선* — `withfig/autocomplete` 에 PR 후 머지 시 subtree pull.
- upstream 머지가 지연되거나 차단되면 `vendor-patches/self/<name>.patch` 로 보관, 빌드 시 적용.
- patch 보관 기준: PR 링크 동봉 + 6개월 이내 upstream 결판 시한.

#### 5.2.B — Upstream 커뮤니티 PR 흡수 ★ 신설 (v1.2)

> **배경**: upstream 의 commit 활동은 둔화됐지만 **issue / PR 은 계속 유입** 됨. Fig 사용자들이 새 CLI 플래그·도구 spec 을 PR 로 올리지만 머지가 사실상 정체. 이 콘텐츠는 MIT 이므로 Nerv 가 cherry-pick 합법. 1,484 → 200+ 점진 확장 (`v1.2` 로드맵) 의 가장 싼 노동력 풀.

**모니터링** (자동, 저비용):

- 신규 워크플로 `.github/workflows/upstream-prs.yml` — `upstream-monitor` 와 동일 cron (매 2주, 1·15일).
- `withfig/autocomplete` 의 open PR 중 다음 조건 만족하는 것 디지스트:
  1. `manifest.json` 의 50개 spec 풀 (또는 §3.2 대체 큐) 의 파일을 변경
  2. 30일 이상 머지 / 거부 답변 없음 (정체 신호)
  3. CI 가 있다면 green
- 결과를 단일 추적 이슈 `tracking: upstream-prs` 에 *갱신* (이슈 N개 양산 X). 신규 후보 / 자취 감춘 후보 / cherry-pick 완료 모두 표 형식.

**Cherry-pick 게이트** (수동 인간 판단):

- 추적 이슈에서 후보 PR 검토.
- 합격 기준: (a) 우리가 ship 하는 spec 의 변경, (b) `nerv-spec-build` 회귀 테스트 통과, (c) 라이선스 호환 자명 (MIT 통째 vendor 의 일부).
- 방법: `git format-patch -1 <upstream-pr-commit>` → `vendor-patches/upstream/upstream-pr-<num>.patch` 로 저장. **subtree 자체는 건드리지 않음** (M0-9 핀 보존 원칙).
- 빌드 적용: `nerv-spec-build` 가 transpile 직전 `vendor-patches/upstream/*.patch` 차례로 적용 (실패 시 해당 patch 만 skip + 빌드 로그 경고).

**라이선스 / 출처**:

- 패치 파일 첫 줄 `From: <원작자>` 가 `git format-patch` 기본 동작으로 보존.
- `vendor-patches/AUTHORS.md` 에 *PR 번호 / 원작자 / 적용 일자 / 영향 spec* 누적 기록.
- NOTICE 갱신 불필요 (MIT 통째 vendor 의 부분 — 이미 포함).
- upstream 이 추후 머지하면: 다음 subtree pull 시 patch 제거 + AUTHORS.md 에 *"merged upstream"* 표기.

**Cadence**:

- M1 0–6주차: 워크플로 활성화 + 첫 cherry-pick 1건 시연 (M1 산출물).
- M1 6–16주차: 매 2주 디지스트 → 1시간 검토 / 사이클.
- v1.0 이후: 월 1회.
- 시간 부담 ≥ 가치 발생 시 즉시 일시 중단 가능 — *옵션 정책*, 차단 요건 아님.

**비목표** (이 정책이 *하지 않는* 것):

- upstream 의 closed/머지된 PR 회수 — 이미 vendor pin 갱신으로 흡수됨.
- 후보 PR 의 자동 cherry-pick — 항상 수동 게이트.
- upstream PR 작성자에게 직접 컨택 — 정책 외 (커뮤니티 매너 영역).

### 5.3 Upstream 정지 — vendor 가 fork 다

> **갱신 (v1.7, 2026-11-26)**: 두 upstream 모두 정지가 확정됐다 — `withfig/autocomplete` 마지막 commit 2025-05-05, `aws/amazon-q-developer-cli-autocomplete` 2025-11-15. 둘 다 핀 = upstream HEAD 라 가져올 변경이 없다. 그래서 별도 GitHub fork 레포(구 절차 `nerv-sh/autocomplete-specs`)를 만들지 않고, **`vendor/` subtree 자체를 forward-only fork 로 본다** (#119·#120 종결).

- 수정 경로는 그대로: spec 데이터 = `vendor-patches/self/` 또는 사용자 overlay (§6.1)·파생 spec (§6.2), 엔진 코드 = `crates/nerv-*` 사본. `vendor/` 직접 편집 금지 (CLAUDE.md §4) 도 유지 — subtree 가 upstream 원본 대조 기준이다.
- NOTICE 의 원본 라이선스·핀 기록은 무변경 (fork 메타 추가 불필요 — 저장소가 바뀌지 않았다).

**모니터링** (`.github/workflows/upstream-monitor.yml`, cron `0 0 1,15 * *`):

- 정지·archived 는 예상 상태라 issue 를 열지 않는다 (구 `fork:trigger` 90일 규칙 폐기 — 남겨두면 2주마다 같은 issue 를 재오픈).
- upstream 기본 브랜치 HEAD 가 workflow 의 `pinned_sha` 와 다르면 (= upstream 재개) `upstream:new-commits:{withfig,aws}` 라벨 issue 를 연다 (라벨당 open 1건 dedup).
- 대응: 새 commit 검토 → 가져올 게 있으면 §5.1 subtree update PR → `pinned_sha` 갱신. 안 가져와도 `pinned_sha` 를 올리면 다음 점검부터 조용해진다.

---

## 6. 라이선스 / NOTICE (v0.6 정정)

| 출처 | 라이선스 | NOTICE 명시 |
|------|----------|-------------|
| `withfig/autocomplete` (spec 데이터) | **ISC** | ✓ v0.6 정정 (v0.5 의 "MIT" 표기 오류 — package.json 확인) |
| `aws/amazon-q-developer-cli-autocomplete` (Rust 엔진 + TS 포팅 원본) | **Apache-2.0 + MIT** dual | ✓ v0.6 신규 (M0-1) |
| 본 프로젝트 | **Apache-2.0** | LICENSE |
| 흡수 crate (`crates/nerv-{pty,term,ipc,proto,integrations,os,util,settings,log,diag,test-macro}/`) | 원본 Apache-2.0 + MIT 라이선스 헤더 보존 | `AUTHORS.md` (M1 0–4주차 작성) |

양립성: ISC → Apache-2.0 prebuilt artifact OK, Apache+MIT → Apache-2.0 OK.

`NOTICE` 의 정확한 형식은 `/NOTICE` 파일 참조 (M0-1 commit aec0e3c8 기준).
빌드 산출물은 ISC 라이선스 헤더 포함.

**배포 채널 (2026-07-20 확정)**: `release.yml` 이 bun `convert:all` +
`build-specs --compress` 를 CI 에서 실행해 release tarball 에 `specs/`
(~10MB gzip + manifest) 를 동봉하고, Homebrew Formula 가 `pkgshare` 로
`share/nerv/specs/` 에 설치한다. 엔진의 `paths::resolve_specs_dir()` 가
user cache (`~/Library/Caches/nerv/specs/`) 에 spec 이 없을 때 이 번들을
읽는다 — 로컬 `build-specs` 실행 (user cache) 은 번들을 *통째로* override.

### 6.1 사용자 overlay — `~/.config/nerv/specs/` (2026-08-25)

upstream `withfig/autocomplete` 는 2025-05 이후 커밋이 없다. 거기 없는 도구
(`claude`, 사내 CLI, 개인 스크립트) 의 spec 을 번들 전체를 다시 빌드하지 않고
**한 파일씩** 얹는 경로가 이 디렉터리다. 계약:

| 항목 | 규칙 |
|------|------|
| 경로 | `~/.config/nerv/specs/<name>.json` 또는 `<name>.json.gz` (loader 가 둘 다 읽음, manifest 불필요) |
| 해석 순서 | `paths::resolve_spec_layers()` → `SpecLayers { overlay, primary }`, 레지스트리 순서 = `[overlay (dir 이 존재할 때 — 비어 있어도 watch 대상), primary]`. primary = 기존 `resolve_specs_dir()` 체인 (user cache → bundled → user 경로). **`NERV_SPECS_DIR` 가 설정되면 그 dir 하나만** — 테스트 격리는 그대로 airtight |
| 충돌 | 같은 stem 이 양쪽에 있으면 overlay **파일이 통째로** 이긴다. subcommand/option 단위 merge 없음 — 번들 spec 을 손보려면 복사해서 전체를 둔다 |
| 파손 | overlay JSON 이 깨지면 그 stem 만 완성 없음 (negative cache, E2 와 동일). 다른 spec 은 영향 없음. `nerv doctor` 가 `user specs` 행을 red 로 표시 |
| schema 게이트 (E5) | primary dir 의 `manifest.json` 만 검사. overlay 에는 manifest 를 두지 않는다 |
| hot-reload | overlay dir 이 **데몬 부팅 시 존재**하면 FSEvents 로 파일 편집·추가·삭제가 다음 키스트로크에 반영. dir 을 부팅 *후* 만들었으면 `nerv stop && nerv start` 1회 |
| uninstall | `~/.config/nerv/` 와 함께 삭제. 보존하려면 `nerv uninstall --keep-config` (uninstall-spec §2 행 6) |
| 포맷 | `crates/nerv-engine/tests/fixtures/specs/*.json` 과 같은 JSON (`name` / `description` / `subcommands` / `options[].names` / `args`). 살아있는 예제 = `examples/specs/claude.json` |

소비자 3곳 (daemon / `nerv doctor` / `nerv spec list`) 은 전부 `resolve_spec_layers()` 를
쓴다 — 한 곳이라도 `resolve_specs_dir()` 단독으로 남으면 doctor 가 데몬과 다른 spec 을 진단한다.

### 6.2 파생 spec — `~/Library/Caches/nerv/derived/` (2026-09-05)

§6.1 이 **손으로 쓰는** 경로라면 이건 **자동** 경로다. 어느 층에도 spec 이 없는 명령을
만나면 데몬이 그 명령에게 자기 `--help` 를 물어 spec 을 만든다. 동기는 §6.1 과 같다
(upstream 정지) — 다르게 푼다: 롱테일은 아무도 손으로 안 쓴다.

| 항목 | 규칙 |
|------|------|
| 경로 | `~/Library/Caches/nerv/derived/<name>.json`. **config 가 아니라 cache** — 설치된 바이너리에서 언제든 재생성되므로 `nerv uninstall` 이 캐시째 지우고 `--keep-config` 도 보존하지 않는다 |
| 층 순서 | `SpecLayers { overlay, primary, derived }` → `[overlay, primary, derived]`. **맨 뒤** — 손으로 쓴 overlay 와 번들이 항상 `--help` 추출본을 이긴다. `NERV_SPECS_DIR` 설정 시 derived 층 없음 |
| 스위치 | `~/.config/nerv/nerv.toml` 의 `[derived] enabled = false` → 층 자체가 사라지고 **어떤 명령도 spawn 되지 않는다**. 기본값 on. 데몬 부팅 시 1회 로드 (변경엔 재시작) |
| 추출 대상 | subcommand 이름 / option 이름 / arg placeholder **만**. generator·동적 값 없음 (`--help` 가 그 의미를 안 담는다) |
| 소스 우선순위 | `--help` → `-h` → `help` → `man`. 선택 기준은 "help 처럼 보이는가" 가 아니라 **파싱 성공** — `ls -h` 는 디렉터리 목록을 뱉는데 길고 여러 줄이라 모양만으로는 통과한다. 그러면 실제로 되는 `man ls` 폴백이 죽는다 (실측: 선택 기준 교체로 `ls` 42 옵션 회복) |
| 임계값 | subcommand ≥ 1 **또는** option ≥ 3. 미달이면 파일을 쓰지 않는다 — usage 에러·버전 배너가 spec 이 되는 것을 막는다. **예외: 명령 이름만 있는 usage 행** (`usage: whoami`, `Usage: /usr/bin/whoami` — 이름 뒤에 아무것도 없음)은 인자 없는 명령의 완전한 설명이라 빈 spec 을 쓴다 (2026-11-13). 안 쓰면 그 명령은 쓸 때마다 spec miss 로 집계된다 (실측 `whoami` 7회). 이름 뒤에 placeholder·플래그가 있으면 예외 아님 |
| 제외 | 경로 형태(`./x`, `/usr/bin/x`), 1글자, 셸 builtin/keyword (`cd`·`export`·`eval`·`if` …) |
| 옵션 행 다중 항목 | 한 행이 `X or Y` 산문 대안(`-irsD or -c command or -O shopt_option`, bash)이면 ` or ` 로 나눠 각각 옵션. 단일대시 + 알파벳만 + 대소문자 혼합 3자 이상(`-irsD`)은 짧은 플래그 묶음 → 글자마다 옵션 (go 식 `-verbose` 는 한 케이스라 제외). 탭 정렬 help 는 탭을 컬럼 브레이크로 (2026-09-16, fixture `help/bash.txt`) |
| 프로그램명 접두 | `Commands:` 행이 전체 호출형(`pi install <source> [-l]`)이면 첫 토큰이 파생 대상 이름과 같을 때 건너뛰고 다음 토큰을 서브커맨드로 잡는다 (2026-09-15, fixture `help/pi.txt`). 안 그러면 매 행이 `pi` 로 파싱돼 마지막 행만 남는다 — 옵션은 충족하니 임계값도 못 잡는 조용한 불량 spec |
| 실행 안전장치 | 셸 경유 없음 (`sh -c` 금지 — alias·rc 영향 0, 인젝션 면 0), `which` 로 **절대경로** 해석 후 argv 배열로 spawn, env 초기화 (`LANG=C`·`TERM=dumb`·`NO_COLOR=1`·`COLUMNS=200`), stdin `/dev/null`, cwd = 임시 디렉터리, 1초 timeout, 출력 256KB cap, ANSI strip. **`PATH` 만 상속** — `#!/usr/bin/env node` 류 스크립트는 최소 PATH 에서 인터프리터를 못 찾는다 (실측: `zeph --help` → `env: node: No such file or directory`). 바이너리는 이미 절대경로로 확정돼 있어 상속이 안전을 깎지 않는다 |
| 실행 시점 | `SpecRegistry::lookup` 의 **백그라운드 populator 스레드** — 키스트로크 경로 아님. 파생을 유발한 키는 빈 결과, 다음 키에 spec 이 온다 (대형 번들 spec 과 같은 계약) |
| 재파생 | 파일 mtime < 바이너리 mtime 일 때만. 그 외엔 디스크 파일 재사용 — 명령을 키입력마다 spawn 하지 않는다 |
| 파손 파일 | 어느 층에 파일이 있는데 파싱만 실패하면 그 stem 은 negative — 파생이 **덮어쓰지 않는다** |
| manifest (E5) | derived 에는 두지 않는다. 게이트는 primary 만 |
| doctor / spec list | derived 층을 **읽기만** 한다 (`load_dirs` 는 파생을 안 한다) — 진단 명령이 사용자 명령을 실행하는 일은 없다 |

### 6.3 분할 spec — `<stem>/<sub>.json[.gz]` (2026-09-18)

한 파일로는 키스트로크 안에 못 읽는 spec 이 있다. 실측(release, 2026-09-18):

| spec | 텍스트 | 파싱 | RSS |
|---|---|---|---|
| aws | 117.2 MB | **1307 ms** | +247 MB |
| gcloud | 36.5 MB | 225 ms | +52 MB |
| 그 다음(mongocli) | 2.0 MB | ~3 ms | +2 MB |

`SPEC_LOAD_SYNC_WAIT`(50 ms) 밖이므로 사용자에겐 "첫 키 빈 결과" 지만, 백그라운드가 1.3초를
태우고 200 MB 바이트 예산을 혼자 넘긴다. 파싱은 **할당 바운드**(117 MB 텍스트 → 247 MB 구조체,
90 MB/s)라 소유 구조체를 만드는 다른 포맷(bincode·postcard)으로 바꿔도 배수 개선에 그친다.
읽는 양을 줄이는 것만이 창 안에 들어간다 — `aws s3 ls` 에 필요한 건 117 MB 중 90 KB 다.

| 항목 | 규칙 |
|------|------|
| 분할 시점 | **빌드 타임** (`build-specs`). 런타임은 stub 을 보고 파일 하나를 더 읽을 뿐 |
| 대상 | 직렬화 길이 > `SPLIT_SPEC_ABOVE_BYTES`(4 MB ≈ 45 ms) 인 spec. 현재 코퍼스에선 aws·gcloud 둘뿐 |
| 무엇을 뺄까 | 최상위 서브커맨드를 **큰 것부터**, 남는 루트가 `SPLIT_ROOT_TARGET_BYTES`(1 MB ≈ 11 ms) 이하가 될 때까지. 서브커맨드당 고정 임계가 아니다 — 64 KB 고정으로 해보니 aws 루트에 7.7 MB(각각은 작지만 합이 큰 136개)가 남았다 |
| 출력 | `<out>/<stem>/<sub>.json[.gz]`. 루트에는 stub 이 남는다: `name`·`aliases`·`description`·`icon`·`priority`·`hidden` + `"external": true`. **부모 레벨이 그리는 것만** 남기고 payload 는 옮긴다 |
| 실측 (aws) | 루트 2.19 MB + 서브트리 343개. `aws ` 첫 호출 **3.9 ms / 409행**, `aws s3 ` 2.0 ms, `aws iam ` 8.5 ms. RSS +5.5 MB. 전부 **첫 키에 착지** (이전: 빈 결과 + 1307 ms 백그라운드) |
| 런타임 | `SpecRegistry::lookup_external(stem, sub)` = `lookup("<stem>/<sub>")`. 캐시·mtime·LRU·바이트 예산·in-flight dedup 을 기존 경로 그대로 쓴다. `/` 든 이름은 **파생 대상이 아니다** (`aws/iam --help` 는 없다) |
| 스플라이스 | `complete_in` 이 명령 단어 뒤 토큰 중 external stub 이름과 맞는 첫 토큰을 찾아 그 서브트리를 루트에 끼워 넣는다. 결과는 분할 전 트리와 **구조적으로 동일** — 파서·워크·emit 은 분할을 모른다. 옵션이 앞설 수 있어(`aws --region x iam`) 첫 토큰만 보지 않는다 |
| 재스플라이스 방지 | 한 칸짜리 memo. 키는 이름이 아니라 **두 `Arc` 의 포인터 동일성** — 파일이 다시 읽히면 다른 `Arc` 가 와서 memo 가 스스로 빗나간다 (신선도 규칙을 두 번 쓰지 않는다) |
| 이름 격리 | 서브트리는 명령이 아니다. `spec_files`(비재귀 `read_dir`)가 디렉터리를 무시하고, `cached_names`/`len` 이 `/` 든 키를 뺀다 — 안 그러면 `nerv _complete "ia"` 가 `iam` 을 명령 이름으로 추천한다 |
| 경로 탈출 | stub 이름은 **데이터**다(overlay 에 사용자가 쓴 spec 일 수 있다). `is_plain_stem` 이 `/`·`\\`·`.`·`..`·빈 문자열을 막는다 |
| `spec list` | 루트 파일 기준으로 센다 — 분할 후 aws 는 SUBS 694(서브트리 제외). 진단 표시이지 완성 능력의 척도가 아니다 |
| 스키마 | manifest `schema_version` **3**. v2 데몬이 v3 캐시를 읽으면 `aws iam ` 이 빈 서브커맨드로 완성된다(조용한 오답) → E5 게이트가 차단 |
| 되돌리기 | 임계값 아래로 내려간 spec 은 다음 빌드에서 서브트리 디렉터리째 삭제된다 — 루트가 더 이상 안 가리키는 파일이 남지 않는다 |

### 6.4 셸 자체 완성 폴백 (compsys, ZLE) — (2026-09-27)

§6.2 의 `--help` 추출은 모양만 준다 — 동적 값(브랜치·PID·패키지)도 서브커맨드별 옵션도 없다. 그런데
사용자 셸에는 CLI 가 직접 설치한 zsh 완성 함수(`_uv`·`_rg`·`_gh` …, 실측 fpath 1001개)가 이미 있다.
손으로 쓴 spec 이 없는 명령에서는 ZLE 위젯이 그 함수에게 묻는다.

| 항목 | 규칙 |
|------|------|
| 신호 | `CompleteResult.unspecced` → IPC `Response::{Suggestions,Empty}.unspecced` (`#[serde(default)]` — 옛 데몬 응답은 false). **판정은 파일이 어느 층에 있나** (`SpecRegistry::has_written_spec` — overlay·primary 에 파일이 있으면 false). 빈 결과로 판정하지 않는다: 아직 파싱 중인 번들 spec 도 첫 키에 빈 결과를 내고, 그때 셸로 넘기면 `git ` 이 한 키 동안 엉뚱한 목록을 보인다 |
| 첫 토큰 | 명령 이름 입력 중에는 항상 false — 명령 이름은 엔진 몫 |
| 파손 파일 | 층에 파일이 있으면 파싱 실패여도 written — 그 명령은 셸로 넘기지 않는다 (§6.2 "파손 파일 negative" 와 같은 규칙) |
| 종료 코드 | `nerv _complete --compsys` 만 5(unspecced)·6(unspecced + 토큰 완성)을 쓴다. 플래그 없으면 기존 0·3·4 그대로 — 업그레이드된 바이너리 아래서 도는 옛 위젯은 모르는 코드를 E1 "daemon not running" 으로 읽는다 |
| 캡처 | 위젯이 `zle -C` 완성 위젯(`__nerv_compsys`)을 같은 셸 안에서 부르고, 그 한 번 동안 `compadd` 를 가로챈다(fzf-tab 과 같은 방식). `-O/-A/-D` 필터 호출은 그대로 통과 — 기록하면 `_describe` 명령이 두 번씩 뜬다. 아무것도 삽입·나열하지 않는다 (`compstate[insert]`·`[list]` 비움) |
| 대상 | `$_comps[<명령>]` 이 그 명령 전용 함수일 때만. `_default`·`_files`·`_normal` 은 어느 명령에나 같은 파일 목록을 주므로 제외. 캡처가 0행이면 derived 행을 그대로 쓴다 |
| 행 | `IPREFIX` + `-P` + `-p` + 후보를 insertion 으로 다시 붙인다 — nerv 는 커서 아래 토큰 전체를 바꾸므로 zsh 가 쪼갠 후보(`--mode=` + `fast`)도 한 토큰이어야 한다. 설명은 `-d` 표시 문자열의 ` -- ` 뒤. 최대 500행 |
| 단어당 1회 | 캡처는 커서 아래 단어의 시작에서 한 번. 같은 디렉터리·같은 앞부분·같은 프롬프트에서 그 단어를 이어 치는 동안은 저장한 행을 셸에서 거른다(`__nerv_compsys_rows`). 단어 모양이 바뀌면 다시 캡처 — 새 `/`(다른 디렉터리), 새 `=`(옵션 값), 앞머리 `-`(옵션). 500행 상한에 잘린 캡처도 재사용하지 않는다(거르기로는 잘린 꼬리를 못 본다). 아무것도 안 맞는 단어는 빈 채로 두고 키마다 다시 묻지 않는다 — 단 `matcher-list` zstyle 이 있으면(oh-my-zsh 기본 대소문자 무시) 앞부분 일치로 비어도 zsh 는 맞출 수 있으므로 다시 묻는다 — matcher 로만 맞는 동안은 Tab 처럼 키마다, 아무것도 안 맞으면 단어당 한 번. 새 프롬프트(`precmd`)에서 캐시를 버린다 — 방금 실행한 명령이 브랜치·프로세스를 바꿨을 수 있다 |
| 느린 명령 | 캡처가 300 ms(그 명령 첫 호출은 1000 ms — autoload·콜드 캐시 비용, 실측 `gh pr ` 콜드 480 ms / 웜 60 ms)를 넘으면 그 셸 수명 동안 그 명령은 캡처하지 않는다. 이번 결과는 그대로 보인다. 셸 안에서 돌아 타임아웃을 걸 수 없으므로 한 번은 기다린다 |
| 끄기 | `NERV_COMPSYS=0` — 위젯이 `--compsys` 를 안 보내 종료 코드도 이전 그대로 |
| 접미사 | `-S` 값(공백 제외 — 위젯이 붙인다), `-f` 후보가 디렉터리면 `/` — `-W` 가 있으면 그 아래(경로가 이미 들어 있다), 없으면 `-p` 아래에서 확인. `-s`(숨은 접미사)는 버린다 — 커서가 항상 줄 끝이라 비어 있다. compadd 옵션은 묶음(`-Qf`, `-qS/`)으로 오므로 zparseopts 대신 글자 단위로 읽는다 |
| 알려진 한계 | tty 를 직접 읽는 완성 함수(`read -k`)는 다음 키를 먹는다. zle 이 터미널을 직접 읽어서 `zle … </dev/null` 로도 못 막는다 (실측 2026-09-27). 캡처 중 멈추는 함수는 Ctrl-C 로 빠져나온다 |

---

## 7. 회귀 정책

### 7.1 Tier 후퇴 차단

- 같은 spec 이 새 vendor commit 에서 **Tier 등급 후퇴** (A→B, A→C, B→C) 시 PR fail.
- 후퇴를 감수해야 한다면 PR 에 `breaking: spec-regression` 라벨 + changelog 명시.

### 7.2 Limited args 변동

- B → B 안에서 `limited_args` 가 *증가* 한 경우 (정적이던 인자가 동적으로 변경) → 경고만, fail X.
- *감소* 한 경우 (동적이던 인자가 정적으로 추출 가능해짐) → 환영, 자동 적용.

### 7.3 SHA 변경 추적

- 모든 spec 의 SHA256 변경은 `manifest.json` 에 기록 (build artifact 의 일부).
- *v1.0 비목표*: 사용자에게 직전 버전 대비 spec 변경을 보여주는 명령 (예: `nerv spec list --changes`). manifest 자체는 사용자가 검사 가능하지만, diff 명령은 빌드 파이프라인 복잡도를 키우므로 v1.1+ 로 이연.

---

## 8. 사용자 시점 정합성

본 문서의 정책이 사용자에게 노출되는 6개 지점:

| 지점 | 정책 항목 |
|------|----------|
| `nerv spec list` 의 TIER 값 (`A` / `B (limited)` / `C (M1)`) + `*`/`+` 범례 | §3.3 |
| `nerv doctor` 의 "specs" 섹션 (`{count} loaded`) | §3.3 |
| §5.1 동적 힌트 메시지 (PLAN.md, error-states.md) | §2 Tier B |
| 릴리즈 노트의 spec 변경 항목 | §7.3 |
| `vendor-patches/AUTHORS.md` 의 흡수 PR 출처 표기 | §5.2.B |
| 릴리즈 노트의 spec 변경 항목 | §7.3 |
| `vendor-patches/AUTHORS.md` 의 흡수 PR 출처 표기 | §5.2.B |

---

## 9. 비목표

- TS 의 *임의의 동적 코드* 를 정적 추론으로 풀어내는 것 (불가능 / 비합리).
- 빌드타임에 generator 명령을 *실제 실행* 해 결과를 캐시 (보안 + 비결정성).
- 사용자의 로컬 환경에서 spec 을 직접 편집하게 하는 것 (v1.0; v2.x 의 spec dev 모드).
- spec 의 i18n / 다국어 description (영문만).
- spec 자동 생성 (CLI `--help` 파싱) — 별도 프로젝트 영역.

---

## 10. M0 산출물 체크리스트 (v0.6 재정의)

v0.5 의 M0-9 산출물 5개 중 3개는 v0.5 에서 완료, 2개는 v0.6 폐기
(자작 transpile / manifest 자작 정의 → loadSpec.ts 포팅이 대체).
새 M0 산출물 (PRD v0.6 §10) 정합:

- [x] M0-9 (v0.5): `vendor/withfig-autocomplete/` subtree + 핀 (`aef52acff8…`)
- [x] M0-9 (v0.5): NOTICE 1차 작성
- [x] M0-9 (v0.5): upstream-monitor.yml (v0.6 = matrix 로 확장, M0-1)
- [x] M0-1 (v0.6): `vendor/aws-autocomplete/` subtree + 핀 (`b654a1be…`) + NOTICE 갱신 (commit aec0e3c8)
- [x] M0-2 (v0.6): filter-repo 12 crate 추출 + workspace 통합 + 4/4 pipeline green (commits 3cdd8adb / 7926e823 / cf6356d4 / 2f2c2b45 / 8aace014)
- [x] M0-3 (v0.6): Rust edition 2024 bump (commit 74ea844c)
- [ ] M0-4 (v0.6): `shell-parser/parser.ts` → `nerv-engine::shell_parser` Rust 포팅
- [ ] M0-5 (v0.6): `parseArguments.ts` → `nerv-engine::spec_parser` Rust 포팅 (상위 50 spec 분량)
- [ ] M0-6 (v0.6): `loadSpec.ts` → `nerv-engine::spec_loader` 포팅 + 빌드타임 50 spec → JSON serialize
- [ ] §3.2 대체 큐 20개 검토 / 확정 (M0-2 변환 결과 기반 외삽 후)
- [ ] `manifest.json` 스키마 v2 정의 (M0-6 의 일부)

## 10.B M1 0–6주차 산출물 체크리스트 (§5.2.B 활성화)

- [ ] `.github/workflows/upstream-prs.yml` — 매 2주 open PR 디지스트
- [ ] `vendor-patches/upstream/` 디렉터리 + `vendor-patches/self/` 디렉터리 분리
- [ ] `vendor-patches/AUTHORS.md` 양식 정의 + 첫 entry
- [ ] `nerv-spec-build` 의 transpile 직전 `vendor-patches/upstream/*.patch` 적용 단계
- [ ] *첫 cherry-pick 1건* — 50개 spec 풀에 영향 주는 upstream PR 1개 흡수 시연 (정책 정합성 검증)

---

## 11. 변경 트리거

- 두 vendor subtree (`withfig-autocomplete` / `aws-autocomplete`) 의 핀 갱신 시 §5.0 표 + §5.1 항목 갱신
- spec schema 의 `schema_version` bump (v2 → v3) 시 §4.1 manifest 형식 갱신
- upstream 재개 (`upstream:new-commits` issue) → §5.1 subtree update 또는 `pinned_sha` 갱신 (§5.3)
- M1 rquickjs opt-in 도입 commit 시 §4.4 의 "M1 산출물" 표기 → "활성 기능" 으로 승격
- v1.1 의 동적 generator (rquickjs) 기본 활성화 검토 시 §2 Tier C 정책 본문 갱신

---

*문서 v1.2 — PLAN.md v0.5 §5.7 + M0-9 의 정밀 명세.*
*v1.0 → v1.1: §5.3 fork 트리거 6개월 → 3개월 단축 + 모니터링 주기 30일 → 2주 (CEO v0.4 리뷰), §7.3 `nerv spec list --changes` v1.1+ 이연.*
*v1.1 → v1.2: §5.1 실제 pin (`aef52acff8…`) 기록, §5.2 를 5.2.A (자체 PR) + **5.2.B (upstream 커뮤니티 PR 흡수)** 로 분할 — `upstream-prs.yml` + `vendor-patches/{upstream,self}/` + `AUTHORS.md`. M1 0–6주차 산출물 체크리스트 §10.B 신설. 사용자 제안 (upstream issue/PR 활용) 반영.*
*v1.3 — PLAN.md v0.6 §0.2 / §5.7 정합. v1.2 → v1.3 변경: §0 헤더에 자작 transpile 폐기 + loadSpec.ts 포팅 명시, §4 빌드 파이프라인 전면 재정의 (build/spec-transpile/ → nerv-engine::{shell_parser, spec_parser, spec_loader}), **§4.4 rquickjs opt-in 신설** (M1 Tier C 회복, deno_core 금지), §5.0 신설 (두 upstream 의 역할 + matrix 모니터링), §5.1 라이선스 ISC 정정, §6 라이선스 표 정정 + 흡수 crate 라이선스 처리, §10 체크리스트를 v0.6 M0-1~6 산출물로 재구성. Tier A/B/C 분류 알고리즘 / classifier 자체 / §3 대체 큐 / §5.2 / §5.3 / §7 회귀 정책은 모두 무변경. 변경 트리거: M1 rquickjs 활성, withfig→fork 트리거 발동, aws-autocomplete EOL 신호 발견 시.*
*v1.4 — `limited_args` / §5.1 힌트 UX 폐기 반영. v1.3 → v1.4 변경: §1 v1.0 결정을 "동적 generator 런타임 실행" (Tier B 직접 spawn + recognizer 회복) 으로 갱신 + v1.4 갱신 박스 추가, §4.1 manifest 예제에서 `limited_args` 제거 (스키마 v2 `SpecMeta = {name, tier, sha256}`). 폐기 근거: M1 에서 Tier B 실행 + well-known recognizer 가 동적완성을 실제로 작동시켜 마킹/힌트 메커니즘 (`Response::DynamicHint` / `LimitedArg`) 이 불필요해짐 → 코드 삭제 (CLAUDE.md §3, first-5-min §8, PLAN §5.1). §2 Tier 분류 / §3~§11 정책 본문은 무변경 (본문의 `limited_args` 언급은 역사적 설계 기록).*
*v1.5 — 파생 spec 층 신설 (2026-09-05). v1.4 → v1.5 변경: **§6.2 신설** — 어느 층에도 spec 이 없는 명령의 `--help`(fallback `man`) 를 데몬이 파싱해 `~/Library/Caches/nerv/derived/` 에 캐시하는 자동 경로. 층 순서 `[overlay, primary, derived]`, `[derived] enabled = false` 스위치, 소스 선택 기준 = 파싱 성공 (모양 기준은 `ls -h` 목록에 속음), 실행 안전장치 (셸 미경유·절대경로·env 초기화·PATH 만 상속·timeout·cap), 백그라운드 populator 에서만 실행, binary mtime 재파생, 파손 파일 negative 유지, doctor/spec list 읽기 전용. §6.1 overlay 계약 무변경 — 파생은 그 *뒤*에 붙는다. Tier A/B/C 분류 / §3~§5 / §7 무변경. 변경 트리거: 새 help 레이아웃 (fixture 4종 밖) 이 파싱 실패로 보고될 때, 컬럼 히스토그램 파서 재설계 착수 시.*
*v1.6 — 셸 자체 완성 폴백 (2026-09-27). v1.5 → v1.6 변경: **§6.4 신설** — 손으로 쓴 spec 이 없는 명령(`unspecced`, 파일 층으로 판정)에서 ZLE 위젯이 zsh compsys 완성 함수의 후보를 쓴다. `_complete --compsys` 종료 코드 5·6. 단어당 1회 캡처 + 셸 내 필터, 300/1000 ms 초과 명령 자동 제외, `NERV_COMPSYS=0`. 층 순서·§6.1~§6.3 무변경. 변경 트리거: PTY 경로(zpty 숨은 셸) 착수, bash·fish 브리지 착수 시.*
*v1.6.1 — §6.2 임계값 예외 (2026-11-13): 명령 이름만 있는 usage 행(`usage: whoami`)은 인자 없는 명령의 빈 spec 으로 쓴다. 층 순서·§6.1·§6.3·§6.4 무변경.*
*v1.7 — §5.3 재정의 (2026-11-26): 두 upstream 정지 확정 → `vendor/` subtree 를 forward-only fork 로 간주, 별도 fork 레포 안 만듦. upstream-monitor 는 정지·archived 대신 핀 이후 새 commit 만 issue (`upstream:new-commits`). #119·#120 종결.*
