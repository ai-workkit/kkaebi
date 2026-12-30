//! 새 판 알림과 설치의 순수한 부분(#1082): 판 비교, 응답 해석, 확인 주기, 설치 방법 판단, 설치·다시 시작 명령의 인자,
//! 직접 교체(#1231)의 판정, 알림 창의 단추와 키. 파일·네트워크·프로세스는 만지지 않는다(그건 bt-app의 `update`가 한다)

use std::cmp::Ordering;
use std::path::Path;

use crate::config::AutoUpdate;

/// 릴리스 응답을 받는 주소(GitHub API의 최신 정식 판)
pub const FEED_URL: &str = "https://api.github.com/repos/ai-workkit/kkaebi/releases/latest";
/// 하루에 한 번
pub const CHECK_INTERVAL_SECS: u64 = 86_400;
/// 응답 글의 크기 상한(읽은 뒤에 본다)
pub const FEED_MAX_BYTES: usize = 1024 * 1024;
/// 상태 파일의 크기 상한
const STATE_MAX_BYTES: usize = 16 * 1024;
const RELEASES_BASE: &str = "https://github.com/ai-workkit/kkaebi/releases/";
/// 직접 교체가 받는 DMG는 이 주소 아래의 것만
const DOWNLOAD_BASE: &str = "https://github.com/ai-workkit/kkaebi/releases/download/";
/// 받을 DMG의 크기 상한(지금 판은 10MB 안팎)
pub const DMG_MAX_BYTES: u64 = 200 * 1024 * 1024;
/// DMG를 받는 시간 상한(초)
const DMG_MAX_SECS: u64 = 600;
/// 우리 앱의 묶음 식별자
pub const BUNDLE_ID: &str = "com.dj258255.kkaebi";
/// 배포본에 서명하는 Apple 팀
pub const TEAM_ID: &str = "KR8RWBD6SY";
/// 준비 폴더 이름의 앞부분. 이 이름이 아닌 폴더는 지우지 않는다
pub const STAGING_PREFIX: &str = ".kkaebi-update-";

/// 유의적 버전. 프리릴리스(`-rc.1`)는 같은 숫자의 정식보다 낮다
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
}

impl Version {
    /// `v0.127.2`, `0.127.2-rc.1`, `0.127.2+빌드`. 숫자 셋이 아니면 없다
    pub fn parse(s: &str) -> Option<Version> {
        let s = s.trim();
        let s = s.strip_prefix('v').unwrap_or(s);
        let s = s.split_once('+').map_or(s, |(a, _)| a);
        let (core, pre) = match s.split_once('-') {
            Some((a, p)) if !p.is_empty() => (a, Some(p.to_string())),
            Some(_) => return None,
            None => (s, None),
        };
        let mut it = core.split('.');
        let mut num = || {
            let t = it.next()?;
            (!t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
                .then(|| t.parse::<u64>().ok())
                .flatten()
        };
        let (major, minor, patch) = (num()?, num()?, num()?);
        it.next().is_none().then_some(Version {
            major,
            minor,
            patch,
            pre,
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// 프리릴리스 식별자 비교(유의적 버전 11항): 숫자끼리는 수로, 숫자는 글자보다 낮고, 앞부분이 같으면 짧은 쪽이 낮다
fn cmp_pre(a: &str, b: &str) -> Ordering {
    let (mut x, mut y) = (a.split('.'), b.split('.'));
    loop {
        match (x.next(), y.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(p), Some(q)) => {
                let o = match (p.parse::<u64>(), q.parse::<u64>()) {
                    (Ok(m), Ok(n)) => m.cmp(&n),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => p.cmp(q),
                };
                if o != Ordering::Equal {
                    return o;
                }
            }
        }
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (Some(a), Some(b)) => cmp_pre(a, b),
            })
    }
}

/// `candidate`가 `current`보다 새 판인가. 어느 쪽이든 읽지 못하면 아니다
pub fn is_newer(candidate: &str, current: &str) -> bool {
    match (Version::parse(candidate), Version::parse(current)) {
        (Some(c), Some(k)) => c > k,
        _ => false,
    }
}

/// 알릴 새 판
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// `v`를 뗀 판(`0.128.0`)
    pub version: String,
    /// 응답의 `published_at`(ISO 8601)
    pub published_at: String,
    pub html_url: String,
    /// `Kkaebi-<판>.dmg`의 바이트 수
    pub size: Option<u64>,
    /// 그 DMG의 `browser_download_url`
    pub url: Option<String>,
    /// 그 DMG의 `digest`(`sha256:…`)
    pub digest: Option<String>,
}

/// 응답 JSON 해석. 초안·프리릴리스면 `Ok(None)`(없는 것으로 본다)
pub fn parse_feed(json: &str) -> Result<Option<Release>, String> {
    if json.len() > FEED_MAX_BYTES {
        return Err("응답이 너무 큽니다".into());
    }
    let v: serde_json::Value = serde_json::from_str(json).map_err(|e| format!("응답을 읽지 못했습니다: {e}"))?;
    let tag = v
        .get("tag_name")
        .and_then(|t| t.as_str())
        .ok_or("응답에 tag_name이 없습니다")?;
    Version::parse(tag).ok_or_else(|| format!("판 번호를 읽지 못했습니다: {}", crate::proto::printable(tag)))?;
    if v.get("draft").and_then(|d| d.as_bool()) == Some(true)
        || v.get("prerelease").and_then(|d| d.as_bool()) == Some(true)
    {
        return Ok(None);
    }
    let version = tag.trim().trim_start_matches('v').to_string();
    let dmg = format!("Kkaebi-{version}.dmg");
    let asset = v.get("assets").and_then(|a| a.as_array()).and_then(|a| {
        a.iter()
            .find(|x| x.get("name").and_then(|n| n.as_str()) == Some(dmg.as_str()))
    });
    let size = asset.and_then(|x| x.get("size")).and_then(|s| s.as_u64());
    let field = |k: &str| {
        asset
            .and_then(|x| x.get(k))
            .and_then(|s| s.as_str())
            .map(str::to_string)
    };
    let (url, digest) = (field("browser_download_url"), field("digest"));
    let text = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    Ok(Some(Release {
        version,
        published_at: text("published_at"),
        html_url: text("html_url"),
        size,
        url,
        digest,
    }))
}

/// 알릴 판을 고른다. 지금 판보다 새로워야 하고, 자동 확인이면 건너뛴 판은 거른다(수동 확인은 건너뛴 판도 보인다)
pub fn pick_update(release: Option<Release>, current: &str, skipped: Option<&str>, manual: bool) -> Option<Release> {
    let r = release?;
    if !is_newer(&r.version, current) {
        return None;
    }
    if !manual && skipped.is_some_and(|s| s == r.version) {
        return None;
    }
    Some(r)
}

/// 앱이 상태 폴더에 남기는 것
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct UpdateState {
    /// 지금까지 실행한 횟수
    pub runs: u64,
    /// 마지막으로 확인한 때(유닉스 초)
    pub last_check: Option<u64>,
    /// 건너뛰기한 판
    pub skipped: Option<String>,
    /// 자동 확인을 묻는 막대를 이미 보였다
    pub asked: bool,
}

/// 상태 글을 읽는다. 망가졌거나 너무 크면 처음 상태
pub fn parse_state(text: &str) -> UpdateState {
    if text.len() > STATE_MAX_BYTES {
        return UpdateState::default();
    }
    serde_json::from_str(text).unwrap_or_default()
}

pub fn render_state(state: &UpdateState) -> String {
    serde_json::to_string_pretty(state).unwrap_or_default()
}

/// 자동으로 확인할 때가 됐는가: 켜져 있고(`check`·`download`), 마지막 확인이 없거나 하루가 지났다.
/// 시계가 크게 뒤로 갔으면(마지막 확인이 하루보다 더 미래) 다시 확인한다
pub fn check_due(auto: AutoUpdate, last_check: Option<u64>, now: u64) -> bool {
    if !auto.checks() {
        return false;
    }
    match last_check {
        None => true,
        Some(last) if last > now => last - now > CHECK_INTERVAL_SECS,
        Some(last) => now - last >= CHECK_INTERVAL_SECS,
    }
}

/// "업데이트를 자동으로 확인할까요?"를 물을 때인가: 키가 없고, 두 번째 실행부터(첫 실행에는 묻지 않음), 아직 묻지 않았다
pub fn should_ask(auto: AutoUpdate, state: &UpdateState) -> bool {
    auto == AutoUpdate::Unset && state.runs >= 2 && !state.asked
}

/// 설치 방법
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallMethod {
    /// macOS 앱 묶음: 깨비가 DMG를 받아 확인하고 묶음을 바꾼다(#1231). brew를 부르지 않는다
    Direct,
    /// Homebrew formula(소스 빌드, Cellar 아래 실행 파일)
    Formula,
    /// 그 밖: 다운로드 페이지를 연다
    Manual,
}

/// 실행 파일이 `<이름>.app/Contents/MacOS/<실행 파일>`이면 그 묶음
pub fn bundle_of_exe(exe: &Path) -> Option<&Path> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let app = contents.parent()?;
    (macos.file_name()? == "MacOS"
        && contents.file_name()? == "Contents"
        && app.extension().is_some_and(|e| e == "app"))
    .then_some(app)
}

/// 앱 묶음 자리인데 직접 교체를 하지 못할 때의 이유
pub const WHY_TRANSLOCATED: &str = "macOS가 앱을 임시 자리에서 실행하고 있어(App Translocation) 바꿀 수 없습니다. Applications 폴더로 옮긴 뒤 다시 여세요";
pub const WHY_NOT_WRITABLE: &str = "앱이 든 폴더에 쓸 수 없어 바꿀 수 없습니다";
pub const WHY_NO_SWAP: &str = "앱이 든 디스크가 두 폴더를 한 번에 맞바꾸지 못해 바꿀 수 없습니다";

/// 설치 방법 판단. `exe`는 실행 파일의 실제 경로, `brew`는 찾은 brew, `macos`는 macOS인가,
/// `writable`은 그 폴더에 쓸 수 있는가, `swappable`은 그 폴더에서 `RENAME_SWAP`이 되는가. 둘째 값은 `Manual`인 이유(말할 것이 있을 때)
pub fn install_method(
    exe: &Path,
    brew: Option<&Path>,
    macos: bool,
    writable: impl Fn(&Path) -> bool,
    swappable: impl Fn(&Path) -> bool,
) -> (InstallMethod, Option<&'static str>) {
    if exe.starts_with("/opt/homebrew/Cellar/kkaebi") || exe.starts_with("/usr/local/Cellar/kkaebi") {
        let method = if brew.is_some() {
            InstallMethod::Formula
        } else {
            InstallMethod::Manual
        };
        return (method, None);
    }
    let Some(app) = bundle_of_exe(exe).filter(|_| macos) else {
        return (InstallMethod::Manual, None);
    };
    if app.components().any(|c| c.as_os_str() == "AppTranslocation") {
        return (InstallMethod::Manual, Some(WHY_TRANSLOCATED));
    }
    // 묶음을 옮기려면 묶음 자신(`..`이 바뀐다)과 그 부모 폴더에 쓸 수 있어야 한다
    if !app.parent().is_some_and(&writable) || !writable(app) {
        return (InstallMethod::Manual, Some(WHY_NOT_WRITABLE));
    }
    if !app.parent().is_some_and(swappable) {
        return (InstallMethod::Manual, Some(WHY_NO_SWAP));
    }
    (InstallMethod::Direct, None)
}

/// 직접 교체가 받을 것
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Download {
    pub url: String,
    pub size: u64,
    /// 소문자 16진수 64자
    pub sha256: String,
}

/// 응답에서 받을 것을 정한다. 주소가 우리 릴리스가 아니거나 크기·digest가 없으면 설치하지 않는다
pub fn download_plan(r: &Release) -> Result<Download, String> {
    let name = format!("/Kkaebi-{}.dmg", r.version);
    let url = r.url.as_deref().ok_or("릴리스에 DMG가 없습니다")?;
    let ours = url.strip_prefix(DOWNLOAD_BASE).is_some_and(|rest| {
        !rest.contains("..")
            && !rest
                .chars()
                .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '%' | '?' | '#' | '\\'))
    });
    if !ours || !url.ends_with(&name) {
        return Err("DMG 주소가 이 저장소의 릴리스가 아닙니다".into());
    }
    let size = r.size.ok_or("릴리스에 DMG 크기가 없습니다")?;
    if size == 0 || size > DMG_MAX_BYTES {
        return Err("DMG 크기가 범위를 벗어납니다".into());
    }
    let sha256 = r
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("릴리스에 DMG의 sha256이 없어 설치하지 않습니다")?
        .to_ascii_lowercase();
    Ok(Download {
        url: url.to_string(),
        size,
        sha256,
    })
}

/// DMG를 받는 curl 명령. https만(리다이렉트 포함), 크기·시간 상한. `-q`는 `~/.curlrc`를 읽지 않는다(맨 앞이어야 함)
pub fn download_curl_argv(plan: &Download, version: &str, out: &Path) -> Vec<String> {
    let mut v = argv(&[
        "-q",
        "-fsSL",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--max-redirs",
        "5",
        "--connect-timeout",
        "15",
    ]);
    v.extend([
        "--max-time".into(),
        DMG_MAX_SECS.to_string(),
        "--max-filesize".into(),
        plan.size.to_string(),
        "-A".into(),
        format!("Kkaebi/{version}"),
        "-o".into(),
        out.to_string_lossy().into_owned(),
        plan.url.clone(),
    ]);
    v
}

/// 받은 파일이 응답과 같은가. `sha256`은 `shasum -a 256`의 출력
pub fn check_download(plan: &Download, size: u64, shasum: &str) -> Result<(), String> {
    if size != plan.size {
        return Err("받은 파일의 크기가 릴리스와 다릅니다".into());
    }
    let got = shasum.split_whitespace().next().unwrap_or("");
    if !got.eq_ignore_ascii_case(&plan.sha256) {
        return Err("받은 파일의 sha256이 릴리스와 다릅니다".into());
    }
    Ok(())
}

/// `codesign -R`에 넣는 요구: Apple이 낸 Developer ID 인증서로, 우리 팀이, 우리 식별자에 한 서명
pub fn code_requirement() -> String {
    format!(
        "=anchor apple generic and identifier \"{BUNDLE_ID}\" \
         and certificate 1[field.1.2.840.113635.100.6.2.6] exists \
         and certificate leaf[field.1.2.840.113635.100.6.1.13] exists \
         and certificate leaf[subject.OU] = \"{TEAM_ID}\""
    )
}

/// `spctl -a -t exec -vv`가 공증된 Developer ID로 받아들였는가. Gatekeeper를 끈 컴퓨터에서는 무엇이든
/// 성공하므로 종료 코드만 보지 않고 출처 줄을 본다
pub fn notarized(success: bool, output: &str) -> bool {
    success && output.lines().any(|l| l.trim() == "source=Notarized Developer ID")
}

/// `14`, `14.0`, `26.3.1`을 비교할 수 있게 세 자리로
fn os_version(s: &str) -> Option<[u64; 3]> {
    let mut out = [0; 3];
    let mut parts = s.trim().split('.');
    for slot in &mut out {
        match parts.next() {
            Some(p) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => *slot = p.parse().ok()?,
            Some(_) => return None,
            None => break,
        }
    }
    (parts.next().is_none() && !s.trim().is_empty()).then_some(out)
}

/// 새 앱의 `LSMinimumSystemVersion`(`min`)이 지금 macOS(`os`) 이하인가. 새 앱에 적혀 있지 않으면 따지지 않는다
pub fn check_min_os(min: Option<&str>, os: &str) -> Result<(), String> {
    let Some(min) = min else { return Ok(()) };
    match (os_version(min), os_version(os)) {
        (Some(need), Some(have)) if need <= have => Ok(()),
        (Some(_), Some(_)) => Err(format!(
            "새 판은 macOS {} 이상이 필요합니다(지금 {})",
            crate::proto::printable(min),
            crate::proto::printable(os)
        )),
        _ => Err("새 판이 요구하는 macOS 판을 확인하지 못했습니다".into()),
    }
}

/// 마지막으로 보던 창과, 보던 창이 바뀐 횟수. 값은 여기 메서드로만 바뀌어 옮겨 간 것을 빠뜨리지 않는다
#[derive(Debug)]
pub struct FocusTrail<W> {
    window: Option<W>,
    moves: u64,
}

impl<W> Default for FocusTrail<W> {
    fn default() -> Self {
        Self { window: None, moves: 0 }
    }
}

impl<W: Copy + PartialEq> FocusTrail<W> {
    pub fn get(&self) -> Option<W> {
        self.window
    }

    pub fn set(&mut self, window: Option<W>) {
        if self.window != window {
            self.window = window;
            self.moves += 1;
        }
    }

    pub fn focus(&mut self, window: W) {
        self.set(Some(window));
    }

    /// 지금까지 옮겨 간 횟수. 나중에 `stayed`에 준다
    pub fn mark(&self) -> u64 {
        self.moves
    }

    /// `mark` 뒤로 `window`를 벗어난 적이 없는가(다녀온 것도 벗어난 것)
    pub fn stayed(&self, window: W, mark: u64) -> bool {
        self.window == Some(window) && self.moves == mark
    }
}

/// 눌러서 시작한 업데이트가 준비됐을 때 스스로 하는 일. 누른 창을 앞에서 벗어난 적 없이 보고 있고 알림 창이
/// 열려 있으며 다른 확인 막대가 없을 때만 다시 시작한다. 아니면 알약으로 두고 사람이 누르기를 기다린다
pub fn ready_action(stayed: bool, focused: bool, dialog_open: bool, bar_open: bool) -> Option<DialogAction> {
    (stayed && focused && dialog_open && !bar_open).then_some(DialogAction::AutoRelaunch)
}

/// 준비한 사본의 `Info.plist`: 우리 앱이고, 알린 판이며, 지금 판보다 높다
pub fn check_staged(id: &str, version: &str, expected: &str, current: &str) -> Result<(), String> {
    if id != BUNDLE_ID {
        return Err("받은 앱의 식별자가 다릅니다".into());
    }
    if Version::parse(version).is_none() || Version::parse(version) != Version::parse(expected) {
        return Err("받은 앱의 판이 알린 판과 다릅니다".into());
    }
    if !is_newer(version, current) {
        return Err("받은 앱이 지금 판보다 새 판이 아닙니다".into());
    }
    Ok(())
}

fn argv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

/// formula 설치 명령들(차례대로, 인자 배열). 앞이 실패하면 멈춘다
pub fn install_argvs(method: InstallMethod, brew: &Path) -> Vec<Vec<String>> {
    let b = brew.to_string_lossy();
    let with = |rest: &[&str]| {
        let mut v = vec![b.to_string()];
        v.extend(rest.iter().map(|s| s.to_string()));
        v
    };
    match method {
        InstallMethod::Formula => vec![with(&["update", "--quiet"]), with(&["upgrade", "kkaebi"])],
        InstallMethod::Direct | InstallMethod::Manual => Vec::new(),
    }
}

/// 이 프로세스가 끝난 뒤 앱을 여는 명령(셸 문자열을 잇지 않고 인자로 넘긴다)
pub fn relaunch_argv(pid: u32, app: &Path) -> Vec<String> {
    vec![
        "/bin/sh".into(),
        "-c".into(),
        r#"while kill -0 "$1" 2>/dev/null; do sleep 0.2; done; exec /usr/bin/open "$2""#.into(),
        "sh".into(),
        pid.to_string(),
        app.to_string_lossy().into_owned(),
    ]
}

/// 응답을 받는 curl 명령(인자 배열). 사용자·호스트 이름은 넣지 않는다
pub fn curl_argv(url: &str, version: &str) -> Vec<String> {
    vec![
        "/usr/bin/curl".into(),
        "-fsSL".into(),
        "--max-time".into(),
        "15".into(),
        "-H".into(),
        "Accept: application/vnd.github+json".into(),
        "-A".into(),
        format!("Kkaebi/{version}"),
        url.into(),
    ]
}

/// `9.9MB`(십진 단위, Sparkle이 쓰는 ByteCountFormatter와 같다)
pub fn format_size(bytes: u64) -> String {
    let b = bytes as f64;
    if bytes >= 100_000_000 {
        format!("{:.0}MB", b / 1e6)
    } else if bytes >= 1_000_000 {
        format!("{:.1}MB", b / 1e6)
    } else if bytes >= 1_000 {
        format!("{:.0}KB", b / 1e3)
    } else {
        format!("{bytes}B")
    }
}

/// `2026-12-05T10:11:12Z` → `2026년 12월 5일`
pub fn format_date(iso: &str) -> Option<String> {
    let date = iso.get(..10)?;
    let mut it = date.split('-');
    let y: u32 = it.next()?.parse().ok()?;
    let m: u32 = it.next()?.parse().ok()?;
    let d: u32 = it.next()?.parse().ok()?;
    if it.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) || !(1970..=9999).contains(&y) {
        return None;
    }
    Some(format!("{y}년 {m}월 {d}일"))
}

/// 알림 창이 어느 단계인가
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    /// 새 판을 알림
    Offer,
    /// formula를 설치하는 중이거나 DMG를 받는 중
    Installing,
    /// 받은 앱을 확인하는 중
    Verifying,
    /// 새 앱을 받아 확인해 두었다: 다시 시작하거나 끝내면 바뀐다
    Ready,
    /// formula를 설치했다(다시 시작할 앱 묶음이 없다)
    Done,
    Failed(String),
}

/// 단추·키가 부르는 일
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogAction {
    /// 설치 시작(실패 뒤 다시 시도 포함)
    Install,
    Relaunch,
    /// 준비가 끝나 사람이 누르지 않고 하는 다시 시작
    AutoRelaunch,
    OpenPage,
    Later,
    Skip,
    OpenNotes,
    /// 아무 일도 하지 않되 키는 PTY로 보내지 않는다
    Swallow,
}

/// 단추(왼쪽부터): 글과 일. 가장 오른쪽이 Enter가 부르는 주 단추
pub fn buttons(phase: &Phase, method: InstallMethod) -> Vec<(&'static str, DialogAction)> {
    use DialogAction::*;
    match phase {
        Phase::Offer => {
            let main = match method {
                InstallMethod::Direct => ("업데이트하고 다시 시작", Install),
                InstallMethod::Formula => ("설치", Install),
                InstallMethod::Manual => ("다운로드 페이지 열기", OpenPage),
            };
            vec![("건너뛰기", Skip), ("나중에", Later), main]
        }
        Phase::Installing | Phase::Verifying => vec![("나중에", Later)],
        Phase::Ready => vec![("나중에", Later), ("다시 시작", Relaunch)],
        Phase::Done => vec![("닫기", Later)],
        Phase::Failed(_) => vec![("나중에", Later), ("다운로드 페이지", OpenPage), ("다시 시도", Install)],
    }
}

/// 알림 창의 키
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogKey {
    Enter,
    Escape,
    Other,
}

/// 알림 창이 떠 있을 때 키가 부르는 일. Esc는 나중에, Enter는 가장 오른쪽 단추(설치). 설치 중 Enter와 다른 키는 삼킨다
pub fn dialog_key(key: DialogKey, phase: &Phase, method: InstallMethod) -> DialogAction {
    match key {
        DialogKey::Escape => DialogAction::Later,
        DialogKey::Enter if matches!(phase, Phase::Installing | Phase::Verifying) => DialogAction::Swallow,
        DialogKey::Enter => buttons(phase, method).last().map_or(DialogAction::Swallow, |b| b.1),
        DialogKey::Other => DialogAction::Swallow,
    }
}

/// 알림 창이 떠 있는 동안 키·글을 PTY로 보내지 않는가
pub fn dialog_swallows_input(dialog_open: bool) -> bool {
    dialog_open
}

/// 알림 창의 단계 줄(없으면 `None`)
pub fn status_line(phase: &Phase, method: InstallMethod) -> Option<String> {
    match phase {
        Phase::Offer if method == InstallMethod::Formula => Some("소스에서 빌드하므로 오래 걸립니다".into()),
        Phase::Offer => None,
        Phase::Installing if method == InstallMethod::Formula => {
            Some("설치 중… 소스에서 빌드하므로 오래 걸립니다".into())
        }
        Phase::Installing => Some("받는 중…".into()),
        Phase::Verifying => Some("서명과 공증을 확인하는 중…".into()),
        Phase::Ready => Some("받아서 확인했습니다. 다시 시작하거나 끝내면 새 판이 됩니다".into()),
        Phase::Done => Some("설치했습니다. 다시 실행하면 새 판이 됩니다".into()),
        Phase::Failed(why) => Some(why.clone()),
    }
}

/// 릴리스 노트 주소: 응답의 주소가 이 저장소의 https 릴리스 주소일 때만 쓰고, 아니면 판 태그 페이지
pub fn notes_url(release: &Release) -> String {
    let u = &release.html_url;
    let clean = u.starts_with(RELEASES_BASE) && !u.chars().any(|c| c.is_control() || c.is_whitespace());
    if clean {
        u.clone()
    } else {
        format!("{RELEASES_BASE}tag/v{}", release.version)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FEED: &str = r#"{
      "tag_name": "v0.128.0",
      "draft": false,
      "prerelease": false,
      "published_at": "2026-12-05T10:11:12Z",
      "html_url": "https://github.com/ai-workkit/kkaebi/releases/tag/v0.128.0",
      "body": "노트",
      "assets": [
        {"name": "Kkaebi-0.128.0.dmg.sha256", "size": 90},
        {"name": "Kkaebi-0.128.0.dmg", "size": 9900000}
      ]
    }"#;

    fn rel(v: &str) -> Release {
        Release {
            version: v.into(),
            published_at: "2026-12-05T00:00:00Z".into(),
            html_url: format!("https://github.com/ai-workkit/kkaebi/releases/tag/v{v}"),
            size: None,
            url: None,
            digest: None,
        }
    }

    #[test]
    fn 판은_숫자로_비교한다() {
        assert!(is_newer("0.127.10", "0.127.9"), "문자열 비교면 0.127.10이 작다");
        assert!(is_newer("v0.128.0", "0.127.99"));
        assert!(is_newer("1.0.0", "0.999.999"));
        assert!(!is_newer("0.127.2", "0.127.2"));
        assert!(!is_newer("0.127.1", "0.127.2"));
    }

    #[test]
    fn 프리릴리스는_정식보다_낮다() {
        assert!(!is_newer("0.128.0-rc.1", "0.128.0"));
        assert!(is_newer("0.128.0", "0.128.0-rc.1"));
        assert!(is_newer("0.128.0-rc.2", "0.128.0-rc.1"));
        assert!(is_newer("0.128.0-rc.10", "0.128.0-rc.9"));
        assert!(is_newer("0.128.0-rc.1", "0.127.9"));
        assert_eq!(Version::parse("0.1.0+빌드7"), Version::parse("0.1.0"));
    }

    #[test]
    fn 읽지_못하는_판은_새_판이_아니다() {
        assert!(!is_newer("nightly", "0.127.2"));
        assert!(!is_newer("0.128", "0.127.2"));
        assert!(!is_newer("0.128.0", "엉터리"));
        assert!(!is_newer("0.128.x", "0.127.2"));
    }

    #[test]
    fn 응답을_해석한다() {
        let r = parse_feed(FEED).unwrap().unwrap();
        assert_eq!(r.version, "0.128.0");
        assert_eq!(r.published_at, "2026-12-05T10:11:12Z");
        assert_eq!(r.html_url, "https://github.com/ai-workkit/kkaebi/releases/tag/v0.128.0");
        assert_eq!(r.size, Some(9_900_000), "`.dmg.sha256`이 아니라 `.dmg`의 크기");
    }

    #[test]
    fn 자산이_없으면_크기가_없다_초안과_프리릴리스는_없는_것이다() {
        let no_asset = FEED.replace("Kkaebi-0.128.0.dmg\"", "Kkaebi-9.9.9.dmg\"");
        assert_eq!(parse_feed(&no_asset).unwrap().unwrap().size, None);
        assert_eq!(
            parse_feed(&FEED.replace("\"draft\": false", "\"draft\": true")),
            Ok(None)
        );
        assert_eq!(
            parse_feed(&FEED.replace("\"prerelease\": false", "\"prerelease\": true")),
            Ok(None)
        );
    }

    #[test]
    fn 망가진_응답은_이유와_함께_오류다() {
        assert!(parse_feed("").is_err());
        assert!(parse_feed("{").is_err());
        assert!(parse_feed("{}").is_err(), "tag_name이 없다");
        assert!(parse_feed(r#"{"tag_name": "nightly"}"#).is_err());
        let big = format!(
            "{{\"tag_name\":\"v1.0.0\",\"body\":\"{}\"}}",
            "a".repeat(FEED_MAX_BYTES)
        );
        assert!(parse_feed(&big).is_err(), "너무 크면 읽지 않는다");
    }

    #[test]
    fn 다른_저장소의_주소는_릴리스_페이지로_바꾼다() {
        let mut r = rel("0.128.0");
        assert_eq!(
            notes_url(&r),
            "https://github.com/ai-workkit/kkaebi/releases/tag/v0.128.0"
        );
        r.html_url = "https://evil.example/x".into();
        assert_eq!(
            notes_url(&r),
            "https://github.com/ai-workkit/kkaebi/releases/tag/v0.128.0"
        );
        r.html_url = "https://github.com/ai-workkit/kkaebi/releases/tag/v0.128.0\n--x".into();
        assert_eq!(
            notes_url(&r),
            "https://github.com/ai-workkit/kkaebi/releases/tag/v0.128.0"
        );
    }

    #[test]
    fn 새_판만_고르고_건너뛴_판은_자동_확인에서_거른다() {
        assert_eq!(
            pick_update(Some(rel("0.128.0")), "0.127.2", None, false),
            Some(rel("0.128.0"))
        );
        assert_eq!(pick_update(Some(rel("0.127.2")), "0.127.2", None, false), None);
        assert_eq!(pick_update(Some(rel("0.127.1")), "0.127.2", None, true), None);
        assert_eq!(pick_update(None, "0.127.2", None, true), None);
        // 건너뛴 판은 자동 확인에서만 거른다
        assert_eq!(
            pick_update(Some(rel("0.128.0")), "0.127.2", Some("0.128.0"), false),
            None
        );
        assert_eq!(
            pick_update(Some(rel("0.128.0")), "0.127.2", Some("0.128.0"), true),
            Some(rel("0.128.0"))
        );
        // 더 새 판이 나오면 다시 알린다
        assert_eq!(
            pick_update(Some(rel("0.128.1")), "0.127.2", Some("0.128.0"), false),
            Some(rel("0.128.1"))
        );
    }

    #[test]
    fn 확인은_하루에_한_번이고_꺼져_있거나_묻기_전이면_하지_않는다() {
        let day = CHECK_INTERVAL_SECS;
        assert!(check_due(AutoUpdate::Check, None, 1_000));
        assert!(!check_due(AutoUpdate::Check, Some(1_000), 1_000 + day - 1));
        assert!(check_due(AutoUpdate::Check, Some(1_000), 1_000 + day));
        assert!(check_due(AutoUpdate::Download, Some(0), day));
        assert!(!check_due(AutoUpdate::Off, None, 1_000));
        assert!(
            !check_due(AutoUpdate::Unset, None, 1_000),
            "답을 듣기 전에는 확인하지 않는다"
        );
        // 시계가 크게 뒤로 갔다
        assert!(check_due(AutoUpdate::Check, Some(10 * day), day));
    }

    #[test]
    fn 처음_실행에는_묻지_않고_두_번째_실행부터_한_번만_묻는다() {
        let st = |runs, asked| UpdateState {
            runs,
            asked,
            ..UpdateState::default()
        };
        assert!(!should_ask(AutoUpdate::Unset, &st(0, false)));
        assert!(!should_ask(AutoUpdate::Unset, &st(1, false)), "첫 실행");
        assert!(should_ask(AutoUpdate::Unset, &st(2, false)));
        assert!(should_ask(AutoUpdate::Unset, &st(9, false)));
        assert!(!should_ask(AutoUpdate::Unset, &st(2, true)), "이미 물었다");
        for a in [AutoUpdate::Off, AutoUpdate::Check, AutoUpdate::Download] {
            assert!(!should_ask(a, &st(5, false)), "{a:?}는 이미 정했다");
        }
    }

    #[test]
    fn 상태는_글로_왕복하고_망가지면_처음으로_돌아간다() {
        let st = UpdateState {
            runs: 3,
            last_check: Some(77),
            skipped: Some("0.128.0".into()),
            asked: true,
        };
        assert_eq!(parse_state(&render_state(&st)), st);
        assert_eq!(parse_state("엉터리"), UpdateState::default());
        assert_eq!(parse_state(""), UpdateState::default());
        assert_eq!(parse_state(r#"{"runs": 4, "앞으로 생길 것": 1}"#).runs, 4);
        assert_eq!(parse_state(&"x".repeat(100_000)), UpdateState::default());
    }

    #[test]
    fn 설치_방법을_가른다() {
        let brew = Path::new("/opt/homebrew/bin/brew");
        let app = Path::new("/Applications/Kkaebi.app/Contents/MacOS/kkaebi");
        let cellar = Path::new("/opt/homebrew/Cellar/kkaebi/0.127.2/bin/kkaebi");
        let cellar_intel = Path::new("/usr/local/Cellar/kkaebi/0.127.2/bin/kkaebi");
        let yes = |_: &Path| true;
        let direct = (InstallMethod::Direct, None);
        assert_eq!(install_method(app, Some(brew), true, yes, yes), direct);
        assert_eq!(install_method(app, None, true, yes, yes), direct, "brew가 없어도 된다");
        let home = Path::new("/x/Apps/깨비.app/Contents/MacOS/kkaebi");
        assert_eq!(install_method(home, None, true, yes, yes), direct);
        assert_eq!(
            install_method(app, Some(brew), false, yes, yes).0,
            InstallMethod::Manual,
            "macOS 밖"
        );
        assert_eq!(
            install_method(app, None, true, |p| p != Path::new("/Applications"), yes),
            (InstallMethod::Manual, Some(WHY_NOT_WRITABLE))
        );
        assert_eq!(
            install_method(app, None, true, |p| p != Path::new("/Applications/Kkaebi.app"), yes),
            (InstallMethod::Manual, Some(WHY_NOT_WRITABLE))
        );
        assert_eq!(
            install_method(app, None, true, yes, |_| false),
            (InstallMethod::Manual, Some(WHY_NO_SWAP)),
            "맞바꾸기를 지원하지 않는 볼륨"
        );
        let moved = Path::new("/private/var/folders/x/T/AppTranslocation/1-2/d/Kkaebi.app/Contents/MacOS/kkaebi");
        assert_eq!(
            install_method(moved, None, true, yes, yes),
            (InstallMethod::Manual, Some(WHY_TRANSLOCATED))
        );
        assert_eq!(
            install_method(cellar, Some(brew), true, yes, yes).0,
            InstallMethod::Formula
        );
        assert_eq!(
            install_method(cellar_intel, Some(brew), false, yes, yes).0,
            InstallMethod::Formula
        );
        assert_eq!(install_method(cellar, None, true, yes, yes).0, InstallMethod::Manual);
        // 묶음이 아닌 자리
        for p in [
            "/x/target/debug/kkaebi",
            "/Applications/Kkaebi.app.evil/Contents/MacOS/kkaebi",
            "/x/Kkaebi.app/MacOS/kkaebi",
            "/opt/homebrew/Cellar/kkaebi-extra/1/bin/kkaebi",
        ] {
            assert_eq!(
                install_method(Path::new(p), Some(brew), true, yes, yes),
                (InstallMethod::Manual, None),
                "{p}"
            );
        }
    }

    #[test]
    fn 누른_창을_벗어난_적이_없을_때만_스스로_다시_시작한다() {
        let mut trail = FocusTrail::default();
        trail.focus(1);
        let mark = trail.mark();
        // 다른 앱에 다녀오는 것은 창을 옮긴 것이 아니다
        trail.focus(1);
        assert!(trail.stayed(1, mark));
        trail.focus(2);
        assert!(!trail.stayed(1, mark), "다른 창을 보고 있다");
        trail.focus(1);
        assert_eq!(trail.get(), Some(1));
        assert!(!trail.stayed(1, mark), "다녀왔다: 그 창에 쓰던 줄이 있을 수 있다");
        trail.set(None);
        assert!(!trail.stayed(1, trail.mark()));
    }

    #[test]
    fn 스스로_하는_다시_시작은_조건이_모두_맞아야_한다() {
        assert_eq!(ready_action(true, true, true, false), Some(DialogAction::AutoRelaunch));
        assert_eq!(ready_action(false, true, true, false), None, "창을 벗어났다");
        assert_eq!(ready_action(true, false, true, false), None, "다른 앱을 쓰고 있다");
        assert_eq!(ready_action(true, true, false, false), None, "알림 창을 닫았다");
        assert_eq!(ready_action(true, true, true, true), None, "다른 확인 막대가 있다");
    }

    #[test]
    fn 새_앱이_더_높은_macos를_요구하면_거절한다() {
        assert!(check_min_os(Some("14.0"), "14.0").is_ok());
        assert!(check_min_os(Some("14.0"), "26.3.1").is_ok());
        assert!(check_min_os(Some("14"), "14.0.0").is_ok());
        assert!(check_min_os(None, "14.0").is_ok());
        assert!(check_min_os(Some("14.1"), "14.0.9").is_err());
        assert!(check_min_os(Some("27.0"), "26.3.1").unwrap_err().contains("27.0"));
        assert!(check_min_os(Some("최신"), "14.0").is_err());
        assert!(check_min_os(Some("14.0"), "").is_err());
    }

    #[test]
    fn 설치_명령은_인자_배열이고_차례가_정해져_있다() {
        let brew = Path::new("/opt/homebrew/bin/brew");
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(
            install_argvs(InstallMethod::Formula, brew),
            vec![
                s(&["/opt/homebrew/bin/brew", "update", "--quiet"]),
                s(&["/opt/homebrew/bin/brew", "upgrade", "kkaebi"]),
            ]
        );
        assert!(install_argvs(InstallMethod::Manual, brew).is_empty());
        assert!(install_argvs(InstallMethod::Direct, brew).is_empty());
    }

    const SHA: &str = "6bfb0b0244fe9383eb5a5507ae07841fad6e6ab6a39a61b12f376b61b8139443";

    fn asset(v: &str) -> Release {
        Release {
            size: Some(10),
            url: Some(format!("{DOWNLOAD_BASE}v{v}/Kkaebi-{v}.dmg")),
            digest: Some(format!("sha256:{SHA}")),
            ..rel(v)
        }
    }

    #[test]
    fn 응답의_dmg_주소와_digest를_읽는다() {
        let json = FEED.replace(
            r#""size": 9900000}"#,
            &format!(
                r#""size": 9900000, "digest": "sha256:{SHA}", "browser_download_url": "{DOWNLOAD_BASE}v0.128.0/Kkaebi-0.128.0.dmg"}}"#
            ),
        );
        let r = parse_feed(&json).unwrap().unwrap();
        let plan = download_plan(&r).unwrap();
        assert_eq!(plan.size, 9_900_000);
        assert_eq!(plan.sha256, SHA);
    }

    #[test]
    fn 우리_릴리스가_아닌_주소와_없는_digest는_받지_않는다() {
        assert!(download_plan(&asset("0.128.0")).is_ok());
        for url in [
            "https://evil.example/ai-workkit/kkaebi/releases/download/v0.128.0/Kkaebi-0.128.0.dmg",
            "http://github.com/ai-workkit/kkaebi/releases/download/v0.128.0/Kkaebi-0.128.0.dmg",
            "https://github.com/evil/kkaebi/releases/download/v0.128.0/Kkaebi-0.128.0.dmg",
            "https://github.com/ai-workkit/kkaebi/releases/download/../../../evil/x/Kkaebi-0.128.0.dmg",
            "https://github.com/ai-workkit/kkaebi/releases/download/%2e%2e/Kkaebi-0.128.0.dmg",
            "https://github.com/ai-workkit/kkaebi/releases/download/v0.128.0/Other-0.128.0.dmg",
            "file:///tmp/Kkaebi-0.128.0.dmg",
        ] {
            let r = Release {
                url: Some(url.into()),
                ..asset("0.128.0")
            };
            assert!(download_plan(&r).is_err(), "{url}");
        }
        for r in [
            Release {
                digest: None,
                ..asset("0.128.0")
            },
            Release {
                digest: Some("sha256:abc".into()),
                ..asset("0.128.0")
            },
            Release {
                digest: Some(format!("md5:{SHA}")),
                ..asset("0.128.0")
            },
            Release {
                size: None,
                ..asset("0.128.0")
            },
            Release {
                size: Some(DMG_MAX_BYTES + 1),
                ..asset("0.128.0")
            },
        ] {
            assert!(download_plan(&r).is_err(), "{r:?}");
        }
    }

    #[test]
    fn 받은_파일은_크기와_sha256이_모두_맞아야_한다() {
        let plan = download_plan(&asset("0.128.0")).unwrap();
        assert!(check_download(&plan, 10, &format!("{SHA}  /x/y.dmg\n")).is_ok());
        assert!(check_download(&plan, 9, &format!("{SHA}  x")).is_err());
        assert!(check_download(&plan, 10, &format!("{}  x", "0".repeat(64))).is_err());
        assert!(check_download(&plan, 10, "").is_err());
    }

    #[test]
    fn dmg_받기는_https만_쓰고_상한이_있다() {
        let plan = download_plan(&asset("0.128.0")).unwrap();
        let a = download_curl_argv(&plan, "0.127.2", Path::new("/s/x.dmg"));
        assert_eq!(a[0], "-q", "-q는 첫 인자여야 curlrc를 읽지 않는다");
        let pair = |k: &str| a.iter().position(|x| x == k).map(|i| a[i + 1].as_str());
        assert_eq!(pair("--proto"), Some("=https"));
        assert_eq!(pair("--proto-redir"), Some("=https"));
        assert_eq!(pair("--max-filesize"), Some("10"));
        assert_eq!(pair("--max-time"), Some("600"));
        assert_eq!(pair("-o"), Some("/s/x.dmg"));
        assert_eq!(a.last(), Some(&plan.url));
    }

    #[test]
    fn 서명_요구는_팀과_식별자와_developer_id를_본다() {
        let r = code_requirement();
        assert!(r.starts_with("=anchor apple generic"), "{r}");
        assert!(r.contains("identifier \"com.dj258255.kkaebi\""), "{r}");
        assert!(r.contains("certificate leaf[subject.OU] = \"KR8RWBD6SY\""), "{r}");
        assert!(r.contains("1.2.840.113635.100.6.1.13"), "{r}");
    }

    #[test]
    fn 공증은_출처_줄까지_본다() {
        let ok = "/x/Kkaebi.app: accepted\nsource=Notarized Developer ID\norigin=…\n";
        assert!(notarized(true, ok));
        assert!(!notarized(false, ok));
        assert!(!notarized(true, "accepted\nsource=Developer ID\n"));
        assert!(!notarized(true, "accepted\noverride=security disabled\n"));
    }

    #[test]
    fn 준비한_앱은_식별자와_판이_맞고_더_새것이어야_한다() {
        let ok = check_staged(BUNDLE_ID, "0.128.0", "0.128.0", "0.127.2");
        assert!(ok.is_ok());
        assert!(check_staged("com.evil.app", "0.128.0", "0.128.0", "0.127.2").is_err());
        assert!(
            check_staged(BUNDLE_ID, "0.128.1", "0.128.0", "0.127.2").is_err(),
            "알린 판과 다름"
        );
        assert!(
            check_staged(BUNDLE_ID, "0.128.0", "0.128.0", "0.128.0").is_err(),
            "같은 판"
        );
        assert!(
            check_staged(BUNDLE_ID, "0.127.0", "0.127.0", "0.127.2").is_err(),
            "낮은 판"
        );
        assert!(check_staged(BUNDLE_ID, "", "0.128.0", "0.127.2").is_err());
    }

    #[test]
    fn 다시_시작_명령은_셸_문자열을_잇지_않고_인자로_넘긴다() {
        let argv = relaunch_argv(4242, Path::new("/Applications/Kkaebi.app"));
        assert_eq!(argv[0], "/bin/sh");
        assert_eq!(argv[1], "-c");
        assert_eq!(
            argv[2],
            r#"while kill -0 "$1" 2>/dev/null; do sleep 0.2; done; exec /usr/bin/open "$2""#
        );
        assert_eq!(&argv[3..], ["sh", "4242", "/Applications/Kkaebi.app"]);
        // 경로에 셸 글자가 있어도 스크립트 글에는 들어가지 않는다
        let argv = relaunch_argv(1, Path::new("/x/$(touch y); `z`.app"));
        assert!(!argv[2].contains("touch"));
        assert_eq!(argv[5], "/x/$(touch y); `z`.app");
    }

    #[test]
    fn curl_명령은_정해진_인자만_쓰고_개인_정보가_없다() {
        let argv = curl_argv(FEED_URL, "0.127.2");
        assert_eq!(
            argv,
            [
                "/usr/bin/curl",
                "-fsSL",
                "--max-time",
                "15",
                "-H",
                "Accept: application/vnd.github+json",
                "-A",
                "Kkaebi/0.127.2",
                FEED_URL
            ]
        );
    }

    #[test]
    fn 크기와_날짜를_보기_좋게_적는다() {
        assert_eq!(format_size(9_900_000), "9.9MB");
        assert_eq!(format_size(12_345_678), "12.3MB");
        assert_eq!(format_size(123_456_789), "123MB");
        assert_eq!(format_size(512_000), "512KB");
        assert_eq!(format_size(900), "900B");
        assert_eq!(format_date("2026-12-05T10:11:12Z").as_deref(), Some("2026년 12월 5일"));
        assert_eq!(format_date("2026-01-31").as_deref(), Some("2026년 1월 31일"));
        assert_eq!(format_date("2026-13-05T00:00:00Z"), None);
        assert_eq!(format_date(""), None);
        assert_eq!(format_date("어제"), None);
    }

    #[test]
    fn 단추는_단계와_설치_방법에_따라_바뀐다() {
        use DialogAction::*;
        let labels = |p: &Phase, m| buttons(p, m).into_iter().map(|b| b.0).collect::<Vec<_>>();
        assert_eq!(
            buttons(&Phase::Offer, InstallMethod::Direct),
            [
                ("건너뛰기", Skip),
                ("나중에", Later),
                ("업데이트하고 다시 시작", Install)
            ]
        );
        assert_eq!(
            labels(&Phase::Offer, InstallMethod::Formula),
            ["건너뛰기", "나중에", "설치"]
        );
        assert_eq!(
            buttons(&Phase::Offer, InstallMethod::Manual),
            [
                ("건너뛰기", Skip),
                ("나중에", Later),
                ("다운로드 페이지 열기", OpenPage)
            ]
        );
        assert_eq!(buttons(&Phase::Installing, InstallMethod::Direct), [("나중에", Later)]);
        assert_eq!(
            buttons(&Phase::Ready, InstallMethod::Direct),
            [("나중에", Later), ("다시 시작", Relaunch)]
        );
        assert_eq!(buttons(&Phase::Done, InstallMethod::Formula), [("닫기", Later)]);
        assert_eq!(
            buttons(&Phase::Failed("x".into()), InstallMethod::Direct),
            [("나중에", Later), ("다운로드 페이지", OpenPage), ("다시 시도", Install)]
        );
    }

    #[test]
    fn esc는_나중에_enter는_설치이고_다른_키는_삼킨다() {
        use DialogAction::*;
        let m = InstallMethod::Direct;
        assert_eq!(dialog_key(DialogKey::Escape, &Phase::Offer, m), Later);
        assert_eq!(dialog_key(DialogKey::Escape, &Phase::Installing, m), Later);
        assert_eq!(dialog_key(DialogKey::Enter, &Phase::Offer, m), Install);
        assert_eq!(
            dialog_key(DialogKey::Enter, &Phase::Offer, InstallMethod::Manual),
            OpenPage
        );
        assert_eq!(dialog_key(DialogKey::Enter, &Phase::Ready, m), Relaunch);
        assert_eq!(
            dialog_key(DialogKey::Enter, &Phase::Installing, m),
            Swallow,
            "설치 중에는 Enter가 아무 일도 하지 않는다"
        );
        assert_eq!(dialog_key(DialogKey::Enter, &Phase::Failed("x".into()), m), Install);
        assert_eq!(
            dialog_key(DialogKey::Enter, &Phase::Done, InstallMethod::Formula),
            Later
        );
        for p in [
            Phase::Offer,
            Phase::Installing,
            Phase::Ready,
            Phase::Done,
            Phase::Failed("x".into()),
        ] {
            assert_eq!(
                dialog_key(DialogKey::Other, &p, m),
                Swallow,
                "{p:?}: 다른 키는 PTY로 가지 않는다"
            );
        }
    }

    #[test]
    fn 알림_창이_떠_있는_동안만_입력을_pty로_보내지_않는다() {
        assert!(dialog_swallows_input(true));
        assert!(!dialog_swallows_input(false));
    }

    #[test]
    fn 단계_줄() {
        let m = InstallMethod::Direct;
        assert_eq!(status_line(&Phase::Offer, m), None);
        assert!(
            status_line(&Phase::Offer, InstallMethod::Formula)
                .unwrap()
                .contains("오래")
        );
        assert!(status_line(&Phase::Installing, m).unwrap().starts_with("받는 중"));
        assert!(status_line(&Phase::Verifying, m).unwrap().contains("확인"));
        assert!(status_line(&Phase::Ready, m).unwrap().contains("다시 시작"));
        assert_eq!(
            status_line(&Phase::Failed("brew 오류".into()), m).as_deref(),
            Some("brew 오류")
        );
    }
}
