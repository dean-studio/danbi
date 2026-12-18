//! Claude Code 사용량 — `~/.claude/projects/**/*.jsonl` 파서 + 집계.
//!
//! 여러 계정: `CLAUDE_CONFIG_DIR=~/.claude-<계정>` 으로 계정별 폴더를 나눠
//! 쓰는 경우가 있어 `~/.claude` 와 `~/.claude-*` 중 `projects/` 가 있는
//! 폴더를 모두 읽고, 이벤트마다 계정(폴더 이름)을 붙여 계정별로도 집계한다.
//!
//! Claude Code 가 매 어시스턴트 응답마다 jsonl 한 줄을 자기 디스크에
//! 기록한다. 그 안의 `message.usage` 필드에는 input/output/cache 토큰이
//! 정확히 박혀 있어, 우리는 OAuth endpoint 호출 없이도 사용량을
//! 100% 복원할 수 있다.
//!
//! ## 파일 구조
//!
//! ```text
//! ~/.claude/projects/
//!   └── -Users-hazbola-works-agent-danbi/   ← cwd 인코딩 (/ → -)
//!         ├── <session-uuid>.jsonl
//!         └── ...
//! ```
//!
//! 각 jsonl 라인 (assistant 메시지) 형식:
//!
//! ```json
//! {
//!   "type": "assistant",
//!   "timestamp": "2026-06-08T13:24:10.753Z",
//!   "cwd": "/Users/hazbola/works/agent/danbi",
//!   "gitBranch": "main",
//!   "sessionId": "...",
//!   "message": {
//!     "model": "claude-opus-4-7",
//!     "id": "msg_bdrk_...",   ← "msg_bdrk_" prefix = Bedrock 응답
//!     "usage": {
//!       "input_tokens": 6,
//!       "output_tokens": 204,
//!       "cache_creation_input_tokens": 22745,
//!       "cache_read_input_tokens": 20251
//!     }
//!   }
//! }
//! ```
//!
//! ## 중복 제거
//!
//! 응답 하나가 블록(thinking/text/tool_use)마다 한 줄씩 기록되고, 줄마다 같은
//! `usage` 가 붙는다(예전 버전은 스트리밍 중 output 만 커지는 값). 재개한
//! 세션은 다른 파일에 같은 응답을 다시 쓰기도 한다. 그래서 `message.id` +
//! `requestId` 가 같은 줄은 응답 1건으로 보고 output 이 가장 큰 줄만 센다.
//!
//! ## 모드 감지
//!
//! - `message.id` 가 `msg_bdrk_` 로 시작 → Bedrock 모드 (종량형)
//! - 그 외 → Anthropic API 모드 (구독형 또는 API key — id 만으로는 구분 불가)
//!
//! ## 캐싱
//!
//! mcp_inbound 와 동일 패턴. (path, mtime, size) 키로 in-memory cache,
//! 변경된 파일만 재파싱. 단비 첫 실행 시 풀스캔, 이후엔 mtime 비교만.

use chrono::{DateTime, Datelike, Local, NaiveDate, TimeZone, Timelike, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};
use std::time::SystemTime;

const DAY_MS: i64 = 86_400_000;

/// 정규화된 한 건의 어시스턴트 응답 사용량.
#[derive(Debug, Clone, Serialize)]
pub struct CcEvent {
    pub ts_ms: i64,
    /// 계정 id — `~/.claude` 는 [`DEFAULT_ACCOUNT`], `~/.claude-hckim` 은 `hckim`.
    pub account: &'static str,
    /// 문자열 필드는 전부 [`intern`] — 이벤트 수십만 건이 같은 세션·cwd·
    /// 모델 문자열을 각자 들고 있으면 그것만 수십 MB 다.
    pub session_id: &'static str,
    /// cwd 디렉토리 절대 경로 (e.g. `/Users/hazbola/works/agent/danbi`).
    pub cwd: &'static str,
    pub model: &'static str,
    /// `bedrock` | `anthropic_api`. id prefix 로만 구분.
    pub backend: &'static str,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// `cache_creation_input_tokens` 합계. 5m + 1h 가 합쳐진 값.
    pub cache_creation_tokens: u64,
    /// `cache_creation.ephemeral_5m_input_tokens` (있으면).
    pub cache_5m_tokens: u64,
    /// `cache_creation.ephemeral_1h_input_tokens` (있으면).
    /// 1h 캐시는 5m 보다 단가가 ~1.6× 비싸서 분리.
    pub cache_1h_tokens: u64,
    pub cache_read_tokens: u64,
    /// `message.id` + `requestId` 해시 — 같은 응답의 여러 줄을 묶는 키.
    /// 0 이면 id 가 없어 묶지 않는다.
    pub dedup_key: u64,
}

// ---------- jsonl 파싱 ----------

#[derive(Deserialize)]
struct RawLine {
    #[serde(rename = "type")]
    ty: Option<String>,
    timestamp: Option<String>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    cwd: Option<String>,
    #[serde(rename = "requestId")]
    request_id: Option<String>,
    message: Option<RawMessage>,
}

#[derive(Deserialize)]
struct RawMessage {
    id: Option<String>,
    model: Option<String>,
    usage: Option<RawUsage>,
}

#[derive(Deserialize)]
struct RawUsage {
    #[serde(default)]
    input_tokens: i64,
    #[serde(default)]
    output_tokens: i64,
    #[serde(default)]
    cache_creation_input_tokens: i64,
    #[serde(default)]
    cache_read_input_tokens: i64,
    /// v0.7.x Claude Code: 5m / 1h 캐시 분리 breakdown.
    /// 없거나 한쪽만 0 인 케이스 정상.
    #[serde(default)]
    cache_creation: Option<RawCacheBreakdown>,
}

#[derive(Deserialize, Default)]
struct RawCacheBreakdown {
    #[serde(default)]
    ephemeral_5m_input_tokens: i64,
    #[serde(default)]
    ephemeral_1h_input_tokens: i64,
}

fn parse_line(line: &str, account: &'static str) -> Option<CcEvent> {
    let raw: RawLine = serde_json::from_str(line).ok()?;
    if raw.ty.as_deref() != Some("assistant") {
        return None;
    }
    let msg = raw.message?;
    let usage = msg.usage?;
    let model = msg.model?;
    let id = msg.id.unwrap_or_default();
    let backend = if id.starts_with("msg_bdrk_") {
        "bedrock"
    } else {
        "anthropic_api"
    };
    let ts = raw.timestamp.as_deref()?;
    let ts_ms = DateTime::parse_from_rfc3339(ts)
        .ok()?
        .with_timezone(&Utc)
        .timestamp_millis();
    let bd = usage.cache_creation.unwrap_or_default();
    let dedup_key = if id.is_empty() {
        0
    } else {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        id.hash(&mut h);
        raw.request_id.as_deref().unwrap_or("").hash(&mut h);
        h.finish().max(1)
    };
    Some(CcEvent {
        ts_ms,
        account,
        session_id: intern(raw.session_id.as_deref().unwrap_or("")),
        cwd: intern(raw.cwd.as_deref().unwrap_or("")),
        model: intern(&model),
        backend,
        input_tokens: usage.input_tokens.max(0) as u64,
        output_tokens: usage.output_tokens.max(0) as u64,
        cache_creation_tokens: usage.cache_creation_input_tokens.max(0) as u64,
        cache_5m_tokens: bd.ephemeral_5m_input_tokens.max(0) as u64,
        cache_1h_tokens: bd.ephemeral_1h_input_tokens.max(0) as u64,
        cache_read_tokens: usage.cache_read_input_tokens.max(0) as u64,
        dedup_key,
    })
}

// ---------- 디스크 walk + 캐시 ----------

/// `~/.claude` 의 계정 id. 빈 문자열이라 `~/.claude-<이름>` 과 겹치지 않는다
/// (빈 접미사 `~/.claude-` 는 건너뜀).
pub const DEFAULT_ACCOUNT: &str = "";

/// Claude Code 설정 폴더 하나 = 계정 하나.
#[derive(Debug, Clone)]
struct AccountDir {
    account: &'static str,
    /// 표시용 경로 (`~/.claude-hckim`).
    dir: String,
    projects: PathBuf,
    /// 남아 있는 transcript 중 가장 오래된 mtime. Claude Code 는 mtime 이
    /// 오래된 파일부터 지우므로, 지워진 파일은 모두 이보다 이전이다.
    oldest_mtime_ms: Option<i64>,
}

/// 계정·세션·cwd·모델 이름을 `&'static str` 로 intern. 이벤트 수십만 건에
/// String 을 하나씩 붙이지 않으려는 것 — 서로 다른 값 수만큼만 leak 된다
/// (세션 수천 개 × 36바이트 수준).
fn intern(name: &str) -> &'static str {
    static NAMES: OnceLock<std::sync::Mutex<std::collections::HashSet<&'static str>>> =
        OnceLock::new();
    let mut set = NAMES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(&n) = set.get(name) {
        return n;
    }
    let leaked: &'static str = Box::leak(name.to_string().into_boxed_str());
    set.insert(leaked);
    leaked
}

/// `~/.claude` + `~/.claude-*` 중 `projects/` 가 있는 폴더. `~/.claude-shared`
/// 처럼 projects 가 없는 공용 폴더는 자연히 빠진다. 심볼릭 링크로 같은
/// projects 를 가리키면 한 번만 센다.
fn account_dirs() -> Vec<AccountDir> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let mut names: Vec<String> = Vec::new();
    if let Ok(rd) = fs::read_dir(&home) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name == ".claude" || name.starts_with(".claude-") {
                names.push(name);
            }
        }
    }
    names.sort();

    let mut seen: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut out = Vec::new();
    for name in names {
        let projects = home.join(&name).join("projects");
        if !projects.is_dir() {
            continue;
        }
        let canon = fs::canonicalize(&projects).unwrap_or_else(|_| projects.clone());
        if !seen.insert(canon) {
            continue;
        }
        let account = match name.strip_prefix(".claude-") {
            Some("") => continue,
            Some(suffix) => intern(suffix),
            None => DEFAULT_ACCOUNT,
        };
        out.push(AccountDir {
            account,
            dir: format!("~/{name}"),
            projects,
            oldest_mtime_ms: None,
        });
    }
    out
}

#[derive(Default)]
struct FileEntry {
    mtime_ms: i64,
    /// stat 으로 본 마지막 파일 크기 (변경 감지용).
    size: u64,
    /// 마지막 개행까지 실제로 소비(파싱)한 바이트 오프셋. transcript 는
    /// append-only 라 다음 refresh 때 이 지점부터 tail 만 읽으면 된다.
    parsed_bytes: u64,
    events: Vec<CcEvent>,
}

#[derive(Default)]
struct Cache {
    files: HashMap<PathBuf, FileEntry>,
    /// 마지막 refresh 때 발견한 계정 폴더 — 사용량 0 인 계정도 목록에 보이게.
    accounts: Vec<AccountDir>,
}

fn cache() -> &'static RwLock<Cache> {
    static C: OnceLock<RwLock<Cache>> = OnceLock::new();
    C.get_or_init(|| RwLock::new(Cache::default()))
}

fn mtime_ms(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn list_jsonl_files(root: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                walk(&path, out);
            } else if ft.is_file()
                && path.extension().and_then(|e| e.to_str()) == Some("jsonl")
            {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    if root.exists() {
        walk(root, &mut out);
    }
    out
}

/// `start` 바이트 오프셋부터 EOF 까지 읽어 **완결된 줄(개행으로 끝나는
/// 줄)만** 파싱한다. 반환값의 두 번째 요소는 마지막 개행 다음 절대
/// 오프셋 — 다음 tail 파싱의 시작점이 된다. 아직 개행으로 끝나지 않은
/// 꼬리(쓰는 중인 부분 줄)는 소비하지 않고 남겨둔다.
fn parse_from(
    path: &Path,
    start: u64,
    account: &'static str,
) -> std::io::Result<(Vec<CcEvent>, u64)> {
    let mut f = fs::File::open(path)?;
    if start > 0 {
        f.seek(SeekFrom::Start(start))?;
    }
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;

    // 마지막 개행 위치까지만 "완결" 로 간주.
    let complete_end = match buf.iter().rposition(|&b| b == b'\n') {
        Some(i) => i + 1,
        None => 0,
    };

    let mut events = Vec::new();
    let mut line_start = 0usize;
    for i in 0..complete_end {
        if buf[i] == b'\n' {
            if let Ok(s) = std::str::from_utf8(&buf[line_start..i]) {
                let t = s.trim();
                // transcript 바이트 대부분은 도구 결과·사용자 메시지 줄이다.
                // 사용량은 `"usage"` 키가 있는 assistant 줄에만 있으므로
                // 그 키가 없는 줄은 JSON 파싱 없이 건너뛴다 (결과 동일).
                if !t.is_empty() && t.contains("\"usage\"") {
                    if let Some(ev) = parse_line(t, account) {
                        push_merged(&mut events, ev);
                    }
                }
            }
            line_start = i + 1;
        }
    }
    events.shrink_to_fit();
    Ok((events, start + complete_end as u64))
}

/// Claude Code 는 응답 하나를 블록마다 한 줄씩, 연달아 기록한다. 같은
/// `dedup_key` 가 바로 앞 이벤트와 이어지면 저장 단계에서 하나로 합친다
/// (output 이 가장 큰 줄을 남김 — `dedup_responses` 와 같은 규칙). 캐시가
/// 들고 있는 이벤트가 절반 가까이 준다. 파일을 넘나드는 중복은 여전히
/// 조회 때 `dedup_responses` 가 거른다.
fn push_merged(events: &mut Vec<CcEvent>, ev: CcEvent) {
    if ev.dedup_key != 0 {
        if let Some(last) = events.last_mut() {
            if last.dedup_key == ev.dedup_key {
                if ev.output_tokens > last.output_tokens {
                    *last = ev;
                }
                return;
            }
        }
    }
    events.push(ev);
}

/// 캐시 반영 액션. 파싱은 락 밖에서 끝내고, 짧게 write-lock 을 잡아
/// 결과만 반영한다.
enum CacheUpdate {
    /// `from` 오프셋부터 tail 만 파싱한 델타. append-only 파일용.
    Append {
        from: u64,
        events: Vec<CcEvent>,
        parsed_bytes: u64,
        mtime_ms: i64,
        size: u64,
    },
    /// 신규 / 잘림·회전 파일 — 전체 재파싱.
    Replace {
        events: Vec<CcEvent>,
        parsed_bytes: u64,
        mtime_ms: i64,
        size: u64,
    },
}

/// 모든 transcript 캐시를 최신화(증분).
///
/// v0.8.3: 예전 구현은 mtime/size 가 바뀐 파일을 **통째로** 다시 파싱했다.
/// Claude Code 가 활성 세션 transcript 에 계속 append 하므로, 팝오버를
/// 열거나 창에 포커스가 갈 때마다 수백 MB(하루 300M 토큰이면 활성 파일
/// 합계 400MB+)를 매번 처음부터 JSON 파싱 → 메뉴바 팝오버 버벅임의 주범.
/// transcript 는 append-only 라, 마지막으로 소비한 오프셋(`parsed_bytes`)
/// 이후의 새 바이트만 파싱한다. 파일이 줄거나(size < parsed_bytes) 사라진
/// 뒤 새로 생기면 전체 재파싱으로 안전하게 폴백.
fn refresh_cache() {
    use crate::warmup::{self, TASK_USAGE};

    // 한 번에 하나만. 앱 시작 직후 사이드바(pulse)·홈 카드·팝오버가 동시에
    // 부르면 각자 같은 파일을 처음부터 파싱해 CPU 를 몇 배로 썼다. 뒤에 온
    // 호출은 앞 호출이 끝나길 기다렸다가, 바뀐 게 없으면 stat 만 하고 끝난다.
    static REFRESH: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one_at_a_time = REFRESH.lock().unwrap_or_else(|e| e.into_inner());

    // 프로세스가 새로 떴으면 지난번 저장해 둔 캐시부터 채운다 — 재부팅
    // 뒤에도 그 이후 늘어난 tail 만 파싱하면 된다.
    load_snapshot_once();

    // 첫 로딩 진행률 — 프런트 "준비 중" 카드가 300ms 마다 읽는다.
    warmup::phase(TASK_USAGE, "listing", 0);
    let mut accounts = account_dirs();
    let files: Vec<(PathBuf, &'static str)> = accounts
        .iter()
        .flat_map(|a| {
            list_jsonl_files(&a.projects)
                .into_iter()
                .map(move |p| (p, a.account))
        })
        .collect();

    // 1) read-lock 으로 이전 상태 스냅샷만 확보 (파싱은 락 밖에서).
    let mut prev: HashMap<PathBuf, (i64, u64, u64)> = HashMap::new();
    if let Ok(cache) = cache().read() {
        for (path, _) in &files {
            if let Some(e) = cache.files.get(path) {
                prev.insert(path.clone(), (e.mtime_ms, e.size, e.parsed_bytes));
            }
        }
    }

    // 2) 먼저 어떤 파일을 어디부터 읽을지만 정한다(metadata 만, 빠름) —
    //    그래야 파싱 단계의 "n / 총 m" 이 실제 남은 양을 가리킨다.
    //    `from` = Some(offset) 이면 tail 만, None 이면 전체.
    let mut plan: Vec<(&PathBuf, &'static str, Option<u64>, i64, u64)> = Vec::new();
    let mut oldest: HashMap<&'static str, i64> = HashMap::new();
    for (path, account) in &files {
        let account = *account;
        let Ok(meta) = fs::metadata(path) else { continue };
        let m = mtime_ms(&meta);
        let s = meta.len();
        let o = oldest.entry(account).or_insert(m);
        *o = (*o).min(m);
        match prev.get(path) {
            // 변화 없음 → skip.
            Some(&(pm, ps, _)) if pm == m && ps == s => {}
            // append-only 성장(또는 mtime 만 갱신) → tail 만.
            Some(&(_, _, parsed)) if s >= parsed => plan.push((path, account, Some(parsed), m, s)),
            // 신규 or 잘림/회전 → 전체.
            _ => plan.push((path, account, None, m, s)),
        }
    }

    // 3) 락 없이 변경분만 파싱.
    warmup::phase(TASK_USAGE, "parsing", plan.len());
    let mut work: Vec<(PathBuf, CacheUpdate)> = Vec::with_capacity(plan.len());
    for (i, (path, account, from, m, s)) in plan.into_iter().enumerate() {
        match from {
            Some(parsed) => {
                if let Ok((events, new_parsed)) = parse_from(path, parsed, account) {
                    work.push((
                        path.clone(),
                        CacheUpdate::Append {
                            from: parsed,
                            events,
                            parsed_bytes: new_parsed,
                            mtime_ms: m,
                            size: s,
                        },
                    ));
                }
            }
            None => {
                if let Ok((events, new_parsed)) = parse_from(path, 0, account) {
                    work.push((
                        path.clone(),
                        CacheUpdate::Replace {
                            events,
                            parsed_bytes: new_parsed,
                            mtime_ms: m,
                            size: s,
                        },
                    ));
                }
            }
        }
        warmup::step(TASK_USAGE, i + 1);
    }
    warmup::phase(TASK_USAGE, "merging", 0);

    for a in &mut accounts {
        a.oldest_mtime_ms = oldest.get(a.account).copied();
    }

    let mut changed = !work.is_empty();

    // 3) 짧게 write-lock 을 잡고 반영 + 죽은 파일 정리.
    if let Ok(mut cache) = cache().write() {
        for (path, update) in work {
            match update {
                CacheUpdate::Append {
                    from,
                    mut events,
                    parsed_bytes,
                    mtime_ms,
                    size,
                } => {
                    // 스냅샷 이후 다른 스레드가 먼저 진행시켰으면(오프셋 불일치)
                    // 이 델타는 버린다 — 이중 집계 방지. 그 파일은 이미 최신.
                    if let Some(entry) = cache.files.get_mut(&path) {
                        if entry.parsed_bytes == from {
                            for ev in events.drain(..) {
                                push_merged(&mut entry.events, ev);
                            }
                            entry.parsed_bytes = parsed_bytes;
                            entry.mtime_ms = mtime_ms;
                            entry.size = size;
                        }
                    }
                    // entry 가 사라졌으면 skip — 다음 refresh 가 전체 재파싱.
                }
                CacheUpdate::Replace {
                    events,
                    parsed_bytes,
                    mtime_ms,
                    size,
                } => {
                    cache.files.insert(
                        path,
                        FileEntry {
                            mtime_ms,
                            size,
                            parsed_bytes,
                            events,
                        },
                    );
                }
            }
        }
        // 사라진 파일은 캐시에서 제거.
        let alive: std::collections::HashSet<&Path> =
            files.iter().map(|(p, _)| p.as_path()).collect();
        let before = cache.files.len();
        cache.files.retain(|p, _| alive.contains(p.as_path()));
        changed |= cache.files.len() != before;
        cache.accounts = accounts;
    }
    if changed {
        save_snapshot_throttled();
    }
    warmup::finish(TASK_USAGE);
}

// ---------- 디스크 스냅샷 ----------
//
// 캐시는 메모리에만 있어서, 앱을 다시 켤 때마다(특히 재부팅 직후) 모든
// 계정의 transcript 를 처음부터 다시 읽었다 — 2026-12 기준 7개 계정
// 17.8GB, release 빌드에서도 20초+. 파싱 결과(파일별 mtime·size·오프셋·
// 이벤트)를 `~/Library/Application Support/danbi/cc_usage_cache.bin` 에
// 저장해 두고 시작 때 읽는다. 내용이 안 맞으면(버전·손상) 버리고 전체 파싱.
// vault 밖이라 watcher·백업·git 과 무관하다.

/// 형식이나 `parse_line` 의 규칙(무엇을 이벤트로 세는지)이 바뀌면 숫자를
/// 올린다 — 옛 파일은 버리고 전체 파싱.
const SNAPSHOT_MAGIC: &[u8; 8] = b"DNBCCU01";
/// 활성 세션이 계속 append 하므로 팝오버를 열 때마다 저장하면 낭비다.
/// 저장 사이 간격 — 그 사이에 꺼져도 다음 시작 때 tail 몇 분치만 더 읽는다.
const SNAPSHOT_SAVE_EVERY_MS: i64 = 5 * 60_000;

fn snapshot_path() -> Option<PathBuf> {
    Some(dirs::config_dir()?.join("danbi").join("cc_usage_cache.bin"))
}

fn load_snapshot_once() {
    static LOADED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if LOADED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let Some(path) = snapshot_path() else { return };
    let Ok(bytes) = fs::read(&path) else { return };
    let Some(files) = decode_snapshot(&bytes) else {
        let _ = fs::remove_file(&path);
        return;
    };
    if let Ok(mut c) = cache().write() {
        if c.files.is_empty() {
            c.files = files;
        }
    }
}

/// 마지막 저장 뒤 [`SNAPSHOT_SAVE_EVERY_MS`] 가 지났으면(또는 이 프로세스에서
/// 아직 저장한 적이 없으면) 인코딩해서 별도 스레드로 쓴다.
fn save_snapshot_throttled() {
    use std::sync::atomic::{AtomicI64, Ordering};
    static LAST_SAVE_MS: AtomicI64 = AtomicI64::new(0);
    let now = chrono::Utc::now().timestamp_millis();
    let last = LAST_SAVE_MS.load(Ordering::Relaxed);
    if last != 0 && now - last < SNAPSHOT_SAVE_EVERY_MS {
        return;
    }
    LAST_SAVE_MS.store(now, Ordering::Relaxed);
    let Some(path) = snapshot_path() else { return };
    let Some(bytes) = cache().read().ok().map(|c| encode_snapshot(&c.files)) else {
        return;
    };
    std::thread::spawn(move || {
        if let Err(e) = write_snapshot(&path, &bytes) {
            eprintln!("[cc_usage] 캐시 저장 실패: {e}");
        }
    });
}

fn write_snapshot(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("bin.tmp-{}", std::process::id()));
    let res = (|| {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

fn remove_snapshot() {
    if let Some(p) = snapshot_path() {
        let _ = fs::remove_file(p);
    }
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

fn put_zigzag(out: &mut Vec<u8>, v: i64) {
    put_varint(out, ((v << 1) ^ (v >> 63)) as u64);
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_varint(out, b.len() as u64);
    out.extend_from_slice(b);
}

struct SnapReader<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> SnapReader<'a> {
    fn varint(&mut self) -> Option<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = *self.b.get(self.i)?;
            self.i += 1;
            v |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(v);
            }
        }
        None
    }
    fn zigzag(&mut self) -> Option<i64> {
        let v = self.varint()?;
        Some(((v >> 1) as i64) ^ -((v & 1) as i64))
    }
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = usize::try_from(self.varint()?).ok()?;
        let end = self.i.checked_add(n)?;
        let s = self.b.get(self.i..end)?;
        self.i = end;
        Some(s)
    }
    fn u64_le(&mut self) -> Option<u64> {
        let s = self.b.get(self.i..self.i + 8)?;
        self.i += 8;
        Some(u64::from_le_bytes(s.try_into().ok()?))
    }
}

/// 문자열 표 + 파일별 이벤트. 숫자는 varint, 시각은 직전 이벤트와의 차이,
/// dedup 해시는 고정 8바이트.
fn encode_snapshot(files: &HashMap<PathBuf, FileEntry>) -> Vec<u8> {
    let mut table: Vec<&'static str> = Vec::new();
    let mut idx: HashMap<&'static str, u64> = HashMap::new();
    let mut id = |s: &'static str| -> u64 {
        *idx.entry(s).or_insert_with(|| {
            table.push(s);
            (table.len() - 1) as u64
        })
    };
    let mut body = Vec::new();
    let entries: Vec<(&str, &FileEntry)> = files
        .iter()
        .filter_map(|(p, e)| Some((p.to_str()?, e)))
        .collect();
    put_varint(&mut body, entries.len() as u64);
    for (path, e) in entries {
        put_bytes(&mut body, path.as_bytes());
        put_zigzag(&mut body, e.mtime_ms);
        put_varint(&mut body, e.size);
        put_varint(&mut body, e.parsed_bytes);
        put_varint(&mut body, e.events.len() as u64);
        let mut prev_ts = 0i64;
        for ev in &e.events {
            put_zigzag(&mut body, ev.ts_ms.wrapping_sub(prev_ts));
            prev_ts = ev.ts_ms;
            for s in [ev.account, ev.session_id, ev.cwd, ev.model, ev.backend] {
                put_varint(&mut body, id(s));
            }
            for n in [
                ev.input_tokens,
                ev.output_tokens,
                ev.cache_creation_tokens,
                ev.cache_5m_tokens,
                ev.cache_1h_tokens,
                ev.cache_read_tokens,
            ] {
                put_varint(&mut body, n);
            }
            body.extend_from_slice(&ev.dedup_key.to_le_bytes());
        }
    }
    let mut out = Vec::with_capacity(body.len() + 64 * 1024);
    out.extend_from_slice(SNAPSHOT_MAGIC);
    put_varint(&mut out, table.len() as u64);
    for s in &table {
        put_bytes(&mut out, s.as_bytes());
    }
    out.extend_from_slice(&body);
    out
}

fn decode_snapshot(b: &[u8]) -> Option<HashMap<PathBuf, FileEntry>> {
    let rest = b.strip_prefix(SNAPSHOT_MAGIC.as_slice())?;
    let mut r = SnapReader { b: rest, i: 0 };
    let n_str = r.varint()? as usize;
    let mut table: Vec<&'static str> = Vec::with_capacity(n_str.min(1 << 20));
    for _ in 0..n_str {
        table.push(intern(std::str::from_utf8(r.bytes()?).ok()?));
    }
    let s = |r: &mut SnapReader| -> Option<&'static str> {
        table.get(usize::try_from(r.varint()?).ok()?).copied()
    };
    let n_files = r.varint()? as usize;
    let mut files = HashMap::with_capacity(n_files.min(1 << 20));
    for _ in 0..n_files {
        let path = PathBuf::from(std::str::from_utf8(r.bytes()?).ok()?);
        let mtime_ms = r.zigzag()?;
        let size = r.varint()?;
        let parsed_bytes = r.varint()?;
        let n_ev = r.varint()? as usize;
        let mut events = Vec::with_capacity(n_ev.min(1 << 20));
        let mut ts = 0i64;
        for _ in 0..n_ev {
            ts = ts.wrapping_add(r.zigzag()?);
            events.push(CcEvent {
                ts_ms: ts,
                account: s(&mut r)?,
                session_id: s(&mut r)?,
                cwd: s(&mut r)?,
                model: s(&mut r)?,
                backend: s(&mut r)?,
                input_tokens: r.varint()?,
                output_tokens: r.varint()?,
                cache_creation_tokens: r.varint()?,
                cache_5m_tokens: r.varint()?,
                cache_1h_tokens: r.varint()?,
                cache_read_tokens: r.varint()?,
                dedup_key: r.u64_le()?,
            });
        }
        files.insert(
            path,
            FileEntry {
                mtime_ms,
                size,
                parsed_bytes,
                events,
            },
        );
    }
    if r.i != rest.len() {
        return None;
    }
    Some(files)
}

/// 캐시를 최신화한 뒤 read-lock 을 잡은 채, 시간순 정렬된 **참조** 슬라이스로
/// 클로저를 실행한다.
///
/// v0.8.0: 예전 `load_all()` 은 84k+ 이벤트(파일별 Vec)를 매 호출마다 새 Vec 로
/// 통째 clone + sort 했다. Claude Code 대시보드 한 번 열면 summarize/daily/monthly
/// 세 경로가 각각 clone → 수십 MB 임시 할당이 반복되며 allocator RSS 고수위를
/// 밀어올렸다. 이제 struct 는 복사하지 않고 포인터(`&CcEvent`)만 모아 정렬한다.
/// Bench hook: fills the transcript cache (read-only on ~/.claude*) and
/// returns how many events it now holds.
#[cfg(test)]
pub(crate) fn bench_warm_cache() -> usize {
    refresh_cache();
    cache()
        .read()
        .map(|c| c.files.values().map(|f| f.events.len()).sum())
        .unwrap_or(0)
}

fn with_events<R>(f: impl FnOnce(&[&CcEvent], &[AccountDir]) -> R) -> R {
    refresh_cache();
    let guard = cache().read();
    let mut refs: Vec<&CcEvent> = Vec::new();
    let mut accounts: &[AccountDir] = &[];
    if let Ok(cache) = guard.as_ref() {
        for entry in cache.files.values() {
            refs.extend(entry.events.iter());
        }
        accounts = &cache.accounts;
    }
    refs.sort_by_key(|e| e.ts_ms);
    let refs = dedup_responses(refs);
    f(&refs, accounts)
}

/// 같은 응답(`dedup_key`)의 여러 줄 중 output 이 가장 큰 줄 하나만 남긴다.
/// 시간순 입력의 순서를 유지한다.
fn dedup_responses(events: Vec<&CcEvent>) -> Vec<&CcEvent> {
    let mut slot: HashMap<u64, usize> = HashMap::with_capacity(events.len());
    let mut out: Vec<&CcEvent> = Vec::with_capacity(events.len());
    for ev in events {
        if ev.dedup_key == 0 {
            out.push(ev);
            continue;
        }
        match slot.get(&ev.dedup_key) {
            Some(&i) => {
                if ev.output_tokens > out[i].output_tokens {
                    out[i] = ev;
                }
            }
            None => {
                slot.insert(ev.dedup_key, out.len());
                out.push(ev);
            }
        }
    }
    out
}

/// 캐시 강제 무효화 — Settings 의 "다시 인덱싱" 버튼 등에서 호출.
pub fn invalidate_cache() {
    if let Ok(mut c) = cache().write() {
        c.files.clear();
    }
    // 저장본도 지워야 다음 시작 때 옛 집계가 되살아나지 않는다.
    remove_snapshot();
}

// ---------- 집계 출력 ----------

#[derive(Debug, Clone, Copy)]
pub enum Range {
    Today,
    Days7,
    Days30,
    Days90,
    All,
}

impl Range {
    pub fn parse(s: &str) -> Range {
        match s {
            "today" => Range::Today,
            "7d" => Range::Days7,
            "30d" => Range::Days30,
            "90d" => Range::Days90,
            "all" => Range::All,
            _ => Range::Days7,
        }
    }
    pub fn window(self) -> (i64, i64) {
        let now = Utc::now().timestamp_millis();
        let to = now + 1;
        let from = match self {
            Range::Today => local_midnight_ms(),
            Range::Days7 => now - 7 * DAY_MS,
            Range::Days30 => now - 30 * DAY_MS,
            Range::Days90 => now - 90 * DAY_MS,
            Range::All => 0,
        };
        (from, to)
    }
    pub fn label(self) -> &'static str {
        match self {
            Range::Today => "today",
            Range::Days7 => "7d",
            Range::Days30 => "30d",
            Range::Days90 => "90d",
            Range::All => "all",
        }
    }
}

fn local_midnight_ms() -> i64 {
    let now = Local::now();
    let date = now.date_naive();
    Local
        .from_local_datetime(&date.and_hms_opt(0, 0, 0).unwrap_or_default())
        .single()
        .map(|dt| dt.timestamp_millis())
        .unwrap_or_else(|| Utc::now().timestamp_millis() - DAY_MS)
}

fn day_label(ts_ms: i64) -> String {
    let dt = Local
        .timestamp_millis_opt(ts_ms)
        .single()
        .unwrap_or_else(|| Local::now());
    dt.format("%Y-%m-%d").to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Totals {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    pub total_tokens: u64,
    pub calls: u64,
    pub sessions: u64,
}

impl Totals {
    /// 다른 Totals 합치기 (월별 fold 등).
    fn merge(&mut self, other: &Totals) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cache_creation_tokens += other.cache_creation_tokens;
        self.cache_read_tokens += other.cache_read_tokens;
        self.total_tokens += other.total_tokens;
        self.calls += other.calls;
        self.sessions += other.sessions;
    }

    fn add(&mut self, ev: &CcEvent) {
        self.input_tokens += ev.input_tokens;
        self.output_tokens += ev.output_tokens;
        self.cache_creation_tokens += ev.cache_creation_tokens;
        self.cache_read_tokens += ev.cache_read_tokens;
        self.total_tokens += ev.input_tokens
            + ev.output_tokens
            + ev.cache_creation_tokens
            + ev.cache_read_tokens;
        self.calls += 1;
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelBreakdown {
    pub model: String,
    pub backend: String,
    pub totals: Totals,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProjectBreakdown {
    /// cwd 절대 경로 (예: `/Users/hazbola/works/agent/danbi`).
    pub cwd: String,
    /// cwd 의 마지막 segment (보기 좋게 — `danbi`).
    pub label: String,
    pub totals: Totals,
}

#[derive(Debug, Clone, Serialize)]
pub struct AccountBreakdown {
    /// 계정 id — 빈 문자열 (= `~/.claude`) 또는 `~/.claude-<id>` 의 `<id>`.
    pub account: String,
    /// 설정 폴더 표시 경로 (`~/.claude-hckim`).
    pub dir: String,
    pub totals: Totals,
}

#[derive(Debug, Clone, Serialize)]
pub struct DailyPoint {
    pub date: String,
    pub totals: Totals,
}

#[derive(Debug, Clone, Serialize)]
pub struct HourlyHeatPoint {
    pub dow: u8,
    pub hour: u8,
    pub tokens: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CcSummary {
    pub from_ms: i64,
    pub to_ms: i64,
    pub range: String,
    /// 추적 ON/OFF — OFF 면 빈 요약이고 UI 가 안내 배너를 보여준다.
    pub enabled: bool,
    pub totals: Totals,
    pub by_model: Vec<ModelBreakdown>,
    pub by_project: Vec<ProjectBreakdown>,
    /// 발견된 모든 계정 (range 내 사용량 0 인 계정 포함), 토큰 많은 순.
    pub by_account: Vec<AccountBreakdown>,
    pub by_backend: HashMap<String, Totals>,
    pub daily: Vec<DailyPoint>,
    pub hourly: Vec<HourlyHeatPoint>,
    /// 오늘 vs 1년 전 오늘 비교 (히스토리 카드용).
    pub year_ago_today: Option<Totals>,
    /// 토큰이 가장 많았던 날 Top 5 (range 내).
    pub top_days: Vec<DailyPoint>,
    /// 안내 문구.
    pub disclaimer: String,
}

const DISCLAIMER_TOKENS: &str =
    "이 숫자는 ~/.claude · ~/.claude-* 의 projects transcript 를 직접 읽어 집계한 토큰량입니다. OAuth endpoint 호출 없이 자기 디스크의 자기 파일만 사용합니다.";

/// 작업 시간 칸 — 이 칸 안에 응답이 하나라도 있으면 그 칸만큼 일한 것으로 본다.
pub const WORK_SLOT_MINUTES: i64 = 5;

/// cwd 하나의 기간 안 활동. `minutes` 는 응답이 있었던 5분 칸 수 × 5
/// — 같은 폴더에서 세션 두 개를 동시에 돌려도 한 번만 센다.
#[derive(Debug, Clone, Serialize)]
pub struct CwdActivity {
    pub cwd: String,
    pub minutes: u64,
    pub tokens: u64,
    pub sessions: u64,
}

/// 기간 `[from_ms, to_ms)` 의 cwd 별 작업 시간·토큰 (시간 순 정렬 아님).
pub fn cwd_activity(from_ms: i64, to_ms: i64) -> Vec<CwdActivity> {
    with_events(|events, _| cwd_activity_of(events, from_ms, to_ms))
}

fn cwd_activity_of(events: &[&CcEvent], from_ms: i64, to_ms: i64) -> Vec<CwdActivity> {
    let slot_ms = WORK_SLOT_MINUTES * 60_000;
    let mut slots: HashMap<&'static str, std::collections::HashSet<i64>> = HashMap::new();
    let mut tokens: HashMap<&'static str, u64> = HashMap::new();
    let mut sessions: HashMap<&'static str, std::collections::HashSet<&'static str>> =
        HashMap::new();
    for &ev in events {
        if ev.ts_ms < from_ms || ev.ts_ms >= to_ms || ev.cwd.is_empty() {
            continue;
        }
        slots.entry(ev.cwd).or_default().insert(ev.ts_ms / slot_ms);
        *tokens.entry(ev.cwd).or_default() += ev.input_tokens
            + ev.output_tokens
            + ev.cache_creation_tokens
            + ev.cache_read_tokens;
        sessions.entry(ev.cwd).or_default().insert(ev.session_id);
    }
    slots
        .into_iter()
        .map(|(cwd, s)| CwdActivity {
            cwd: cwd.to_string(),
            minutes: s.len() as u64 * WORK_SLOT_MINUTES as u64,
            tokens: tokens.get(cwd).copied().unwrap_or(0),
            sessions: sessions.get(cwd).map(|s| s.len() as u64).unwrap_or(0),
        })
        .collect()
}

pub fn summarize(range: Range) -> CcSummary {
    let (from_ms, to_ms) = range.window();
    with_events(|events, accounts| {
        summarize_events(events, accounts, from_ms, to_ms, range.label())
    })
}

fn summarize_events(
    events: &[&CcEvent],
    accounts: &[AccountDir],
    from_ms: i64,
    to_ms: i64,
    range_label: &str,
) -> CcSummary {
    let mut totals = Totals::default();
    let mut by_model: HashMap<(&'static str, &'static str), Totals> = HashMap::new();
    let mut by_project: HashMap<&'static str, Totals> = HashMap::new();
    let mut by_backend: HashMap<&'static str, Totals> = HashMap::new();
    let mut by_account: HashMap<&'static str, Totals> = HashMap::new();
    let mut by_day: BTreeMap<String, Totals> = BTreeMap::new();
    let mut by_hour: HashMap<(u8, u8), u64> = HashMap::new();
    let mut sessions: std::collections::HashSet<&'static str> = std::collections::HashSet::new();

    for &ev in events {
        if ev.ts_ms < from_ms || ev.ts_ms >= to_ms {
            continue;
        }
        totals.add(ev);
        sessions.insert(ev.session_id);

        let key = (ev.model, ev.backend);
        by_model.entry(key).or_default().add(ev);

        by_project.entry(ev.cwd).or_default().add(ev);
        by_backend.entry(ev.backend).or_default().add(ev);
        by_account.entry(ev.account).or_default().add(ev);

        let day = day_label(ev.ts_ms);
        by_day.entry(day).or_default().add(ev);

        let dt = Local
            .timestamp_millis_opt(ev.ts_ms)
            .single()
            .unwrap_or_else(|| Local::now());
        let dow = dt.weekday().num_days_from_sunday() as u8;
        let hour = dt.hour() as u8;
        let bucket = by_hour.entry((dow, hour)).or_insert(0);
        *bucket += ev.input_tokens
            + ev.output_tokens
            + ev.cache_creation_tokens
            + ev.cache_read_tokens;
    }
    totals.sessions = sessions.len() as u64;

    let mut by_model_vec: Vec<ModelBreakdown> = by_model
        .into_iter()
        .map(|((model, backend), totals)| ModelBreakdown {
            model: model.to_string(),
            backend: backend.to_string(),
            totals,
        })
        .collect();
    by_model_vec.sort_by(|a, b| b.totals.total_tokens.cmp(&a.totals.total_tokens));

    let mut by_project_vec: Vec<ProjectBreakdown> = by_project
        .into_iter()
        .map(|(cwd, totals)| {
            let label = Path::new(cwd)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(cwd)
                .to_string();
            ProjectBreakdown { cwd: cwd.to_string(), label, totals }
        })
        .collect();
    by_project_vec.sort_by(|a, b| b.totals.total_tokens.cmp(&a.totals.total_tokens));
    by_project_vec.truncate(10);

    let mut by_account_vec: Vec<AccountBreakdown> = accounts
        .iter()
        .map(|a| AccountBreakdown {
            account: a.account.to_string(),
            dir: a.dir.clone(),
            totals: by_account.remove(a.account).unwrap_or_default(),
        })
        .collect();
    // 폴더가 사라졌지만 캐시에 이벤트가 남은 계정 (다음 refresh 전까지).
    for (account, totals) in by_account {
        by_account_vec.push(AccountBreakdown {
            account: account.to_string(),
            dir: String::new(),
            totals,
        });
    }
    by_account_vec.sort_by(|a, b| {
        b.totals
            .total_tokens
            .cmp(&a.totals.total_tokens)
            .then_with(|| a.account.cmp(&b.account))
    });

    let daily: Vec<DailyPoint> = by_day
        .into_iter()
        .map(|(date, totals)| DailyPoint { date, totals })
        .collect();

    let mut top_days = daily.clone();
    top_days.sort_by(|a, b| b.totals.total_tokens.cmp(&a.totals.total_tokens));
    top_days.truncate(5);

    let hourly: Vec<HourlyHeatPoint> = by_hour
        .into_iter()
        .map(|((dow, hour), tokens)| HourlyHeatPoint { dow, hour, tokens })
        .collect();

    let year_ago_today = compute_year_ago_today(events);

    CcSummary {
        from_ms,
        to_ms,
        range: range_label.to_string(),
        enabled: true,
        totals,
        by_model: by_model_vec,
        by_project: by_project_vec,
        by_account: by_account_vec,
        by_backend: by_backend.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
        daily,
        hourly,
        year_ago_today,
        top_days,
        disclaimer: DISCLAIMER_TOKENS.to_string(),
    }
}

fn compute_year_ago_today(events: &[&CcEvent]) -> Option<Totals> {
    let today = Local::now().date_naive();
    let target = NaiveDate::from_ymd_opt(today.year() - 1, today.month(), today.day())?;
    let target_str = target.format("%Y-%m-%d").to_string();
    let mut totals = Totals::default();
    let mut hit = false;
    for &ev in events {
        if day_label(ev.ts_ms) == target_str {
            totals.add(ev);
            hit = true;
        }
    }
    hit.then_some(totals)
}

// ---------- 영속 히스토리 (v0.7.1) ----------
//
// 매번 transcript 풀스캔하면 1년치면 50MB+ 이 되어 카드 갱신 100ms+
// 들어감. 이를 피하려고 "어제까지" 의 일별 합계를 디스크에 영속.
//
// 전략:
//   1. 오늘만 transcript 실시간 집계
//   2. 어제 이전은 history.jsonl 에서 읽어옴 (이미 finalize 됨)
//   3. 캐시 miss 인 과거 날짜 = transcript 에서 한 번 계산 후 history.jsonl 에 append
//   4. 단가가 바뀌어도 finalize 된 과거는 그대로 (그게 사용자가 그 시점에 본 청구액)
//
// 파일 위치: ~/.danbi/cc_billing_history.jsonl (vault 아님 — git 노이즈 회피)

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HistoryRow {
    date: String,
    totals: Totals,
    /// finalize 된 시각 (디버그용).
    finalized_at_ms: i64,
    /// 집계 방식 버전. [`HISTORY_SCHEMA`] 보다 낮은 예전 행(필드 없음 = 0)은
    /// `~/.claude` 만, 응답 중복까지 더해 센 값이라 transcript 가 남아 있으면
    /// 다시 finalize 한다.
    #[serde(default)]
    schema: u32,
}

/// 1 = 모든 계정(`~/.claude` + `~/.claude-*`) + 응답 중복 제거.
const HISTORY_SCHEMA: u32 = 1;

fn history_path() -> Option<PathBuf> {
    Some(dirs::config_dir()?.join("danbi").join("cc_billing_history.jsonl"))
}

fn load_history() -> HashMap<String, HistoryRow> {
    let mut out = HashMap::new();
    let Some(path) = history_path() else {
        return out;
    };
    let Ok(text) = fs::read_to_string(&path) else {
        return out;
    };
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(row) = serde_json::from_str::<HistoryRow>(line) {
            // 같은 날짜가 여러 번 append 됐으면 마지막 것 (최신 finalize) 유지.
            out.insert(row.date.clone(), row);
        }
    }
    out
}

fn append_history(row: &HistoryRow) {
    let Some(path) = history_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let line = serde_json::to_string(row).unwrap_or_default();
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        use std::io::Write;
        let _ = writeln!(f, "{line}");
    }
}

/// 어제까지의 (날짜, Totals) 를 history 우선, 없으면 transcript 에서 한 번
/// 계산 후 history 에 finalize. 오늘은 호출자가 따로 transcript 실시간 집계.
fn finalized_daily(events: &[&CcEvent], accounts: &[AccountDir]) -> BTreeMap<String, Totals> {
    let today = day_label(Utc::now().timestamp_millis());
    let mut history = load_history();

    let now_ms = Utc::now().timestamp_millis();
    for (date, totals) in days_to_finalize(events, &history, &today, accounts) {
        let row = HistoryRow {
            date: date.clone(),
            totals,
            finalized_at_ms: now_ms,
            schema: HISTORY_SCHEMA,
        };
        append_history(&row);
        history.insert(date, row);
    }

    // history 의 모든 날짜 (오늘 제외) 를 결과에 합침.
    let mut out = BTreeMap::new();
    for (date, row) in history {
        if date == today {
            continue;
        }
        out.insert(date, row.totals);
    }
    out
}

/// 새로 finalize 할 (날짜, Totals).
///
/// - history 에 없는 날짜: transcript 로 센다.
/// - 예전 schema 행: 예전 값은 `~/.claude` 만, 중복까지 더해 센 값이다.
///   그날 `~/.claude` transcript 가 온전히 남아 있으면 모든 계정을 다시 센
///   값으로 바꾼다. 일부라도 지워졌을 수 있으면 다시 세면 오히려 줄어들므로
///   예전 값은 그대로 두고 다른 계정분만 더한다. 어느 쪽이든 schema 를 올려
///   다음부터는 건너뛴다.
fn days_to_finalize(
    events: &[&CcEvent],
    history: &HashMap<String, HistoryRow>,
    today: &str,
    accounts: &[AccountDir],
) -> BTreeMap<String, Totals> {
    // 지워진 `~/.claude` transcript 는 모두 남은 파일 중 가장 오래된 mtime
    // 이전 것이므로, 그 다음 날부터는 그날 기록이 온전하다.
    let complete_from: Option<String> = accounts
        .iter()
        .find(|a| a.account == DEFAULT_ACCOUNT)
        .and_then(|a| a.oldest_mtime_ms)
        .map(|ms| day_label(ms + DAY_MS));

    #[derive(Default)]
    struct Day {
        all: Totals,
        others: Totals,
        has_default: bool,
    }
    let mut days: BTreeMap<String, Day> = BTreeMap::new();
    for &ev in events {
        let day = day_label(ev.ts_ms);
        if day == today {
            continue;
        }
        if history.get(&day).is_some_and(|r| r.schema >= HISTORY_SCHEMA) {
            continue;
        }
        let d = days.entry(day).or_default();
        d.all.add(ev);
        if ev.account == DEFAULT_ACCOUNT {
            d.has_default = true;
        } else {
            d.others.add(ev);
        }
    }

    let mut out: BTreeMap<String, Totals> = BTreeMap::new();
    for (date, d) in days {
        let totals = match history.get(&date) {
            None => d.all,
            Some(_)
                if d.has_default
                    && complete_from.as_deref().is_some_and(|f| date.as_str() >= f) =>
            {
                d.all
            }
            Some(old) => {
                let mut t = old.totals.clone();
                t.merge(&d.others);
                t
            }
        };
        out.insert(date, totals);
    }
    for (date, row) in history {
        if row.schema < HISTORY_SCHEMA && date != today && !out.contains_key(date) {
            out.insert(date.clone(), row.totals.clone());
        }
    }
    out
}

/// 일별 히스토리 (90일 sparkline / 달력 잔디용 — 빈 날짜 0 으로 채움).
///
/// v0.7.1+: 어제까지 = history.jsonl 에서, 오늘 = transcript 실시간.
pub fn daily_series(days: u32) -> Vec<DailyPoint> {
    let now = Utc::now().timestamp_millis();
    let from = now - (days as i64) * DAY_MS;
    let today = day_label(now);

    with_events(|events, accounts| {
        let mut by_day = finalized_daily(events, accounts);

        // 오늘은 transcript 에서 실시간 집계.
        let mut today_totals = Totals::default();
        for &ev in events {
            if day_label(ev.ts_ms) == today {
                today_totals.add(ev);
            }
        }
        by_day.insert(today.clone(), today_totals);

        // 빈 날짜 0 으로 채움 (sparkline / 잔디 길이 보장).
        let mut filled: BTreeMap<String, Totals> = BTreeMap::new();
        for d in 0..=days as i64 {
            let ts = now - (days as i64 - d) * DAY_MS;
            let day = day_label(ts);
            if ts < from {
                continue;
            }
            filled.insert(day.clone(), by_day.remove(&day).unwrap_or_default());
        }

        filled
            .into_iter()
            .map(|(date, totals)| DailyPoint { date, totals })
            .collect()
    })
}

/// 월별 히스토리 (전체 — 청구 추이).
///
/// v0.7.1+: 어제까지 = history.jsonl 에서 월 단위 fold, 오늘 = transcript.
pub fn monthly_series() -> Vec<DailyPoint> {
    let today = day_label(Utc::now().timestamp_millis());

    with_events(|events, accounts| {
        let by_day = finalized_daily(events, accounts);

        // history 의 모든 어제까지 + 오늘 transcript.
        let mut by_month: BTreeMap<String, Totals> = BTreeMap::new();
        for (date, totals) in &by_day {
            let key = date[..7].to_string(); // "YYYY-MM"
            by_month.entry(key).or_default().merge(totals);
        }
        // 오늘
        let mut today_totals = Totals::default();
        for &ev in events {
            if day_label(ev.ts_ms) == today {
                today_totals.add(ev);
            }
        }
        let key_today = today[..7].to_string();
        by_month.entry(key_today).or_default().merge(&today_totals);

        by_month
            .into_iter()
            .map(|(date, totals)| DailyPoint { date, totals })
            .collect()
    })
}

/// 영속 히스토리 강제 재빌드 — 단가 보정 후 사용자가 "처음부터 다시" 원할
/// 때 호출. cc_billing_history.jsonl 을 비우고 다음 호출 때 finalize 다시.
pub fn reset_history() -> std::io::Result<()> {
    let Some(path) = history_path() else {
        return Ok(());
    };
    if path.exists() {
        fs::remove_file(&path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(
        ts_ms: i64,
        model: &str,
        backend: &str,
        in_t: u64,
        out_t: u64,
        cc: u64,
        cr: u64,
    ) -> CcEvent {
        CcEvent {
            ts_ms,
            account: DEFAULT_ACCOUNT,
            session_id: "s",
            cwd: "/x/danbi",
            model: intern(model),
            backend: intern(backend),
            input_tokens: in_t,
            output_tokens: out_t,
            cache_creation_tokens: cc,
            cache_5m_tokens: cc,
            cache_1h_tokens: 0,
            cache_read_tokens: cr,
            dedup_key: 0,
        }
    }

    #[test]
    fn cwd_activity_counts_five_minute_slots_once() {
        let m = 60_000;
        let base = 1_000 * 5 * m; // 칸 경계에 맞춘 시각
        let a = ev(base, "m", "anthropic_api", 1, 1, 0, 0);
        let b = ev(base + 2 * m, "m", "anthropic_api", 1, 1, 0, 0); // 같은 칸
        let c = ev(base + 7 * m, "m", "anthropic_api", 1, 1, 0, 0); // 다음 칸
        let mut other = ev(base + m, "m", "anthropic_api", 5, 5, 0, 0);
        other.cwd = "/x/other";
        let late = ev(base + 100 * m, "m", "anthropic_api", 1, 1, 0, 0); // 기간 밖
        let refs = vec![&a, &b, &c, &other, &late];
        let mut rows = cwd_activity_of(&refs, base, base + 30 * m);
        rows.sort_by(|x, y| x.cwd.cmp(&y.cwd));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].cwd, "/x/danbi");
        assert_eq!(rows[0].minutes, 10);
        assert_eq!(rows[0].tokens, 6);
        assert_eq!(rows[0].sessions, 1);
        assert_eq!(rows[1].minutes, 5);
    }

    #[test]
    fn parse_assistant_with_bedrock_id() {
        let line = r#"{"type":"assistant","timestamp":"2026-06-08T13:24:10.753Z","sessionId":"s1","cwd":"/x","gitBranch":"main","message":{"id":"msg_bdrk_abc","model":"claude-opus-4-7","usage":{"input_tokens":6,"output_tokens":204,"cache_creation_input_tokens":22745,"cache_read_input_tokens":20251}}}"#;
        let e = parse_line(line, DEFAULT_ACCOUNT).unwrap();
        assert_eq!(e.backend, "bedrock");
        assert_eq!(e.input_tokens, 6);
        assert_eq!(e.cache_creation_tokens, 22745);
    }

    #[test]
    fn parse_assistant_with_anthropic_api_id() {
        let line = r#"{"type":"assistant","timestamp":"2026-06-08T13:24:10.753Z","message":{"id":"msg_01abc","model":"claude-sonnet-4-6","usage":{"input_tokens":100,"output_tokens":50}}}"#;
        let e = parse_line(line, DEFAULT_ACCOUNT).unwrap();
        assert_eq!(e.backend, "anthropic_api");
    }

    #[test]
    fn parse_skips_user_and_mode_lines() {
        assert!(parse_line(r#"{"type":"user","message":{}}"#, DEFAULT_ACCOUNT).is_none());
        assert!(parse_line(r#"{"type":"mode","mode":"normal"}"#, DEFAULT_ACCOUNT).is_none());
    }

    #[test]
    fn totals_sum_all_token_kinds() {
        let mut t = Totals::default();
        let e = ev(0, "claude-opus-4-7", "bedrock", 1000, 500, 200, 100);
        t.add(&e);
        assert_eq!(t.input_tokens, 1000);
        assert_eq!(t.output_tokens, 500);
        assert_eq!(t.cache_creation_tokens, 200);
        assert_eq!(t.cache_read_tokens, 100);
        assert_eq!(t.total_tokens, 1800);
        assert_eq!(t.calls, 1);
    }

    #[test]
    fn summarize_aggregates_totals_and_sorts_by_tokens() {
        let now = Utc::now().timestamp_millis();
        let events = vec![
            ev(now - 1000, "claude-opus-4-7", "bedrock", 1000, 500, 0, 0),
            ev(now - 2000, "claude-sonnet-4-6", "bedrock", 1000, 500, 0, 0),
            ev(now - 3000, "claude-opus-4-7", "anthropic_api", 100, 50, 0, 0),
        ];
        let refs: Vec<&CcEvent> = events.iter().collect();
        let s = summarize_events(&refs, &[], 0, now + 1, "all");
        assert_eq!(s.totals.calls, 3);
        assert!(s.by_model.len() >= 2);
        assert!(s.by_backend.contains_key("bedrock"));
        assert!(s.by_backend.contains_key("anthropic_api"));
        // 토큰 많은 순 정렬 확인.
        assert!(
            s.by_model[0].totals.total_tokens >= s.by_model[1].totals.total_tokens
        );
    }

    #[test]
    fn summarize_lists_every_account_including_idle_ones() {
        let now = Utc::now().timestamp_millis();
        let mut a = ev(now - 1000, "claude-opus-4-7", "anthropic_api", 100, 0, 0, 0);
        a.account = intern("hckim");
        let b = ev(now - 2000, "claude-opus-4-7", "anthropic_api", 10, 0, 0, 0);
        let events = vec![a, b];
        let refs: Vec<&CcEvent> = events.iter().collect();
        let dirs = vec![
            AccountDir {
                account: DEFAULT_ACCOUNT,
                dir: "~/.claude".into(),
                projects: PathBuf::from("/x/.claude/projects"),
                oldest_mtime_ms: None,
            },
            AccountDir {
                account: intern("bomyi"),
                dir: "~/.claude-bomyi".into(),
                projects: PathBuf::from("/x/.claude-bomyi/projects"),
                oldest_mtime_ms: None,
            },
            AccountDir {
                account: intern("hckim"),
                dir: "~/.claude-hckim".into(),
                projects: PathBuf::from("/x/.claude-hckim/projects"),
                oldest_mtime_ms: None,
            },
        ];
        let s = summarize_events(&refs, &dirs, 0, now + 1, "all");
        let names: Vec<&str> = s.by_account.iter().map(|a| a.account.as_str()).collect();
        assert_eq!(names, vec!["hckim", "", "bomyi"]);
        assert_eq!(s.by_account[0].totals.total_tokens, 100);
        assert_eq!(s.by_account[0].dir, "~/.claude-hckim");
        assert_eq!(s.by_account[2].totals.calls, 0);
        assert_eq!(s.totals.total_tokens, 110);
    }

    #[test]
    fn consecutive_lines_of_one_response_merge_on_store() {
        let mut v = Vec::new();
        let mut a = ev(1, "m", "anthropic_api", 10, 1, 0, 0);
        a.dedup_key = 5;
        let mut b = ev(2, "m", "anthropic_api", 10, 7, 0, 0);
        b.dedup_key = 5;
        let mut c = ev(3, "m", "anthropic_api", 10, 2, 0, 0);
        c.dedup_key = 6;
        let d = ev(4, "m", "anthropic_api", 10, 2, 0, 0); // no key → kept
        let d2 = ev(5, "m", "anthropic_api", 10, 2, 0, 0);
        for e in [a, b, c, d, d2] {
            push_merged(&mut v, e);
        }
        assert_eq!(v.len(), 4);
        assert_eq!(v[0].output_tokens, 7, "largest output line kept");
        assert_eq!(v[1].dedup_key, 6);
    }

    #[test]
    fn same_response_lines_share_dedup_key() {
        let a = r#"{"type":"assistant","timestamp":"2026-10-13T01:00:00.000Z","requestId":"req_1","message":{"id":"msg_01a","model":"claude-opus-4-7","usage":{"input_tokens":2,"output_tokens":8}}}"#;
        let b = r#"{"type":"assistant","timestamp":"2026-10-13T01:00:01.000Z","requestId":"req_1","message":{"id":"msg_01a","model":"claude-opus-4-7","usage":{"input_tokens":2,"output_tokens":225}}}"#;
        let c = r#"{"type":"assistant","timestamp":"2026-10-13T01:00:02.000Z","requestId":"req_2","message":{"id":"msg_01b","model":"claude-opus-4-7","usage":{"input_tokens":2,"output_tokens":5}}}"#;
        let (a, b, c) = (
            parse_line(a, DEFAULT_ACCOUNT).unwrap(),
            parse_line(b, DEFAULT_ACCOUNT).unwrap(),
            parse_line(c, DEFAULT_ACCOUNT).unwrap(),
        );
        assert_ne!(a.dedup_key, 0);
        assert_eq!(a.dedup_key, b.dedup_key);
        assert_ne!(a.dedup_key, c.dedup_key);
    }

    #[test]
    fn dedup_counts_each_response_once_with_largest_output() {
        let mut a1 = ev(1, "m", "anthropic_api", 2, 8, 100, 1000);
        let mut a2 = ev(2, "m", "anthropic_api", 2, 225, 100, 1000);
        let mut a3 = ev(3, "m", "anthropic_api", 2, 225, 100, 1000);
        let mut b = ev(4, "m", "anthropic_api", 2, 5, 0, 0);
        a1.dedup_key = 7;
        a2.dedup_key = 7;
        a3.dedup_key = 7;
        b.dedup_key = 9;
        let no_id_1 = ev(5, "m", "anthropic_api", 1, 1, 0, 0);
        let no_id_2 = ev(6, "m", "anthropic_api", 1, 1, 0, 0);
        let events = vec![a1, a2, a3, b, no_id_1, no_id_2];
        let refs = dedup_responses(events.iter().collect());
        assert_eq!(refs.len(), 4);
        assert_eq!(refs[0].output_tokens, 225);
        let s = summarize_events(&refs, &[], 0, 100, "all");
        assert_eq!(s.totals.calls, 4);
        assert_eq!(s.totals.output_tokens, 225 + 5 + 1 + 1);
        assert_eq!(s.totals.cache_read_tokens, 1000);
    }

    #[test]
    fn days_to_finalize_recounts_only_fully_retained_old_rows() {
        let day = |d: &str| {
            Local
                .from_local_datetime(
                    &NaiveDate::parse_from_str(d, "%Y-%m-%d")
                        .unwrap()
                        .and_hms_opt(12, 0, 0)
                        .unwrap(),
                )
                .unwrap()
                .timestamp_millis()
        };
        let row = |date: &str, total: u64, schema: u32| HistoryRow {
            date: date.into(),
            totals: Totals {
                total_tokens: total,
                ..Default::default()
            },
            finalized_at_ms: 0,
            schema,
        };
        let at = |d: &str, tokens: u64, account: &'static str| {
            let mut e = ev(day(d), "m", "anthropic_api", tokens, 0, 0, 0);
            e.account = account;
            e
        };
        let hckim = intern("hckim");
        let mut history = HashMap::new();
        // 가장 오래된 ~/.claude 파일(09-10)보다 이전 → 일부만 남았을 수 있음.
        history.insert("2026-09-05".to_string(), row("2026-09-05", 900, 0));
        // 온전히 남은 날짜의 예전 행 → 다시 셈.
        history.insert("2026-10-01".to_string(), row("2026-10-01", 999, 0));
        // transcript 가 하나도 없는 예전 행 → 값 유지.
        history.insert("2026-08-01".to_string(), row("2026-08-01", 555, 0));
        // 최신 행 → 건드리지 않음.
        history.insert("2026-10-02".to_string(), row("2026-10-02", 777, HISTORY_SCHEMA));

        let events = vec![
            at("2026-09-05", 5, DEFAULT_ACCOUNT),
            at("2026-09-05", 7, hckim),
            at("2026-10-01", 10, DEFAULT_ACCOUNT),
            at("2026-10-01", 1, hckim),
            at("2026-10-02", 20, DEFAULT_ACCOUNT),
            at("2026-10-03", 30, hckim),
            at("2026-10-13", 40, DEFAULT_ACCOUNT),
        ];
        let accounts = vec![AccountDir {
            account: DEFAULT_ACCOUNT,
            dir: "~/.claude".into(),
            projects: PathBuf::from("/x/.claude/projects"),
            oldest_mtime_ms: Some(day("2026-09-10")),
        }];
        let refs: Vec<&CcEvent> = events.iter().collect();
        let out = days_to_finalize(&refs, &history, "2026-10-13", &accounts);
        let got: Vec<(&str, u64)> = out
            .iter()
            .map(|(d, t)| (d.as_str(), t.total_tokens))
            .collect();
        assert_eq!(
            got,
            vec![
                ("2026-08-01", 555),
                ("2026-09-05", 907),
                ("2026-10-01", 11),
                ("2026-10-03", 30),
            ]
        );
    }

    /// 저장본을 읽으면 원래 캐시와 같아야 하고, 망가진 파일은 통째로 버린다.
    #[test]
    fn snapshot_round_trips_and_rejects_corruption() {
        let mut files = HashMap::new();
        files.insert(
            PathBuf::from("/x/.claude-a/projects/p/s1.jsonl"),
            FileEntry {
                mtime_ms: 1_797_000_000_123,
                size: 12_345,
                parsed_bytes: 12_000,
                events: vec![
                    CcEvent {
                        account: intern("a"),
                        dedup_key: u64::MAX - 3,
                        cache_1h_tokens: 9,
                        ..ev(1_797_000_000_000, "claude-opus-4-7", "bedrock", 10, 20, 7, 300_000)
                    },
                    ev(1_796_999_000_000, "claude-haiku-4-5", "anthropic_api", 0, u64::MAX, 0, 1),
                ],
            },
        );
        files.insert(
            PathBuf::from("/x/.claude/projects/q/s2.jsonl"),
            FileEntry { mtime_ms: -5, size: 0, parsed_bytes: 0, events: vec![] },
        );
        let bytes = encode_snapshot(&files);
        let back = decode_snapshot(&bytes).expect("decode");
        assert_eq!(back.len(), 2);
        for (p, e) in &files {
            let b = &back[p];
            assert_eq!((b.mtime_ms, b.size, b.parsed_bytes), (e.mtime_ms, e.size, e.parsed_bytes));
            assert_eq!(format!("{:?}", b.events), format!("{:?}", e.events));
        }
        assert!(decode_snapshot(&bytes[..bytes.len() - 1]).is_none());
        let mut extra = bytes.clone();
        extra.push(0);
        assert!(decode_snapshot(&extra).is_none());
        assert!(decode_snapshot(b"DNBCCU00").is_none());
    }

    /// 실제 ~/.claude* 로 확인: 저장본 + tail 로 채운 캐시가 파일마다 처음부터
    /// 다시 파싱한 결과와 같은지. 읽기만 한다 (저장본은 앱과 같은 위치에 씀).
    /// `cargo test --release --lib snapshot_matches_full_parse -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn snapshot_matches_full_parse() {
        refresh_cache();
        let c = cache().read().unwrap();
        let accounts = account_dirs();
        let (mut same, mut skipped) = (0usize, 0usize);
        for (path, entry) in &c.files {
            let Ok(meta) = fs::metadata(path) else { skipped += 1; continue };
            if mtime_ms(&meta) != entry.mtime_ms || meta.len() != entry.size {
                skipped += 1; // 그 사이 바뀐 활성 파일
                continue;
            }
            let account = accounts
                .iter()
                .find(|a| path.starts_with(&a.projects))
                .map(|a| a.account)
                .unwrap_or(DEFAULT_ACCOUNT);
            let (fresh, parsed) = parse_from(path, 0, account).unwrap();
            assert_eq!(parsed, entry.parsed_bytes, "{}", path.display());
            assert_eq!(format!("{:?}", fresh), format!("{:?}", entry.events), "{}", path.display());
            same += 1;
        }
        eprintln!("[snapshot] 일치 {same}개 · 건너뜀 {skipped}개");
        assert!(same > 0);
    }

    #[test]
    fn intern_returns_same_pointer() {
        let a = intern("junseo");
        let b = intern(&String::from("junseo"));
        assert!(std::ptr::eq(a, b));
    }
}
