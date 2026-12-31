//! 앱 묶음 직접 교체(#1231, ADR-127): DMG를 받아 확인하고, 같은 볼륨의 준비 폴더에 둔 사본과 지금 묶음을
//! 한 번에 맞바꾼다. 판정은 `bt_core::update`(순수), 여기는 명령 실행과 파일이다.
//!
//! - 설치하는 것은 우리 팀이 Developer ID로 서명하고 Apple이 공증한 더 새 판뿐이다. 이 확인을 끄는 환경 변수나 설정은 없다
//! - quarantine 표시를 지우거나 Gatekeeper를 끄지 않는다
//! - 실패하면 지금 묶음은 그대로다. 지우는 것은 우리가 만들어 적어 둔 준비 폴더뿐이다
// 윈도우 등에서는 아래 `other`의 빈 함수만 쓰인다
#![cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code, unused_imports))]

use std::path::{Path, PathBuf};
use std::time::Duration;

use bt_core::update::{self as core_upd, Release};

/// 지금 하는 일(알림 창에 보인다)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Downloading,
    Verifying,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// 다른 깨비(또는 이 깨비의 앞선 일)가 업데이트를 하고 있다
    Busy,
    Failed(String),
}

impl Error {
    pub fn message(&self) -> String {
        match self {
            Error::Busy => "다른 깨비가 업데이트하고 있습니다. 그 깨비를 끝낸 뒤 다시 시도하세요".into(),
            Error::Failed(why) => why.clone(),
        }
    }
}

/// 부르는 외부 명령. 배포본은 `system()`만 쓴다(시험만 다른 것을 넣는다)
#[derive(Debug, Clone)]
pub struct Tools {
    curl: PathBuf,
    hdiutil: PathBuf,
    ditto: PathBuf,
    codesign: PathBuf,
    spctl: PathBuf,
    plutil: PathBuf,
    shasum: PathBuf,
    sw_vers: PathBuf,
    /// 준비 폴더의 사본을 앱 목록에서 뺀다. 문서에 없는 시스템 도구라 없을 수 있다
    lsregister: PathBuf,
    /// DMG를 받아 붙이는 임시 폴더를 만들 곳. 앱이 든 볼륨이 아니라 이 컴퓨터의 임시 폴더
    work_root: PathBuf,
    /// `curl`(자체 상한) 밖의 명령 하나가 쓸 수 있는 시간
    limit: Duration,
    /// 끝낼 때 교체하며 돌리는 명령의 상한. 사람이 종료를 기다리므로 짧다
    exit_limit: Duration,
}

impl Tools {
    pub fn system() -> Tools {
        Tools {
            curl: "/usr/bin/curl".into(),
            hdiutil: "/usr/bin/hdiutil".into(),
            ditto: "/usr/bin/ditto".into(),
            codesign: "/usr/bin/codesign".into(),
            spctl: "/usr/sbin/spctl".into(),
            plutil: "/usr/bin/plutil".into(),
            shasum: "/usr/bin/shasum".into(),
            sw_vers: "/usr/bin/sw_vers".into(),
            lsregister: "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister".into(),
            work_root: std::env::temp_dir(),
            limit: Duration::from_secs(120),
            exit_limit: Duration::from_secs(15),
        }
    }
}

/// 받아 확인까지 끝난 새 앱. 들고 있는 동안 다른 깨비는 업데이트하지 못한다(잠금)
#[derive(Debug)]
pub struct Prepared {
    /// 바꿀 묶음
    pub target: PathBuf,
    staging: PathBuf,
    pub version: String,
    _lock: Lock,
}

/// 업데이트 잠금. 닫기만 기다리지 않고 놓을 때 직접 푼다: 다른 스레드가 띄우는 명령이 `exec` 하기 전까지
/// 같은 열린 파일을 물고 있어, 닫기만으로는 잠깐 잠긴 채로 남는다
#[derive(Debug)]
struct Lock(std::fs::File);

impl Drop for Lock {
    fn drop(&mut self) {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let _ = rustix::fs::flock(&self.0, rustix::fs::FlockOperation::Unlock);
    }
}

/// 준비 결과를 창 이벤트로 넘긴다(이벤트는 복제할 수 있어야 해서 한 번만 꺼내는 상자에 담는다)
#[derive(Debug, Clone)]
pub struct Delivery(std::sync::Arc<std::sync::Mutex<Option<Result<Prepared, Error>>>>);

impl Delivery {
    pub fn new(result: Result<Prepared, Error>) -> Delivery {
        Delivery(std::sync::Arc::new(std::sync::Mutex::new(Some(result))))
    }
    pub fn take(&self) -> Option<Result<Prepared, Error>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use imp::{apply, cleanup, discard, prepare, swappable, take_error, writable};

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod imp {
    use super::*;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    use std::process::{Command, Output, Stdio};
    use std::sync::mpsc::Receiver;
    use std::time::Instant;

    /// SIGINT를 보낸 뒤 스스로 끝나기를 기다리는 시간
    const INT_GRACE: Duration = Duration::from_secs(3);

    use rustix::fs::{Access, CWD, FlockOperation, RenameFlags};

    const LOCK_FILE: &str = "update.lock";
    /// 우리가 만든 준비 폴더의 경로(한 줄에 하나). 잠금을 든 쪽만 고친다
    const STAGING_FILE: &str = "update-staging";
    /// 끝낼 때 교체하지 못한 이유. 다음 실행이 읽고 지운다
    const ERROR_FILE: &str = "update-error";
    const APP_NAME: &str = "Kkaebi.app";

    /// 이 사용자가 그 자리에 쓸 수 있는가(읽기 전용 볼륨 포함)
    pub fn writable(path: &Path) -> bool {
        rustix::fs::access(path, Access::WRITE_OK).is_ok()
    }

    /// `dir`에서 두 폴더를 한 번에 맞바꿀 수 있는가(`RENAME_SWAP`). 빈 폴더 둘로 해 보고 지운다
    pub fn swappable(dir: &Path) -> bool {
        let name = |side: &str| {
            dir.join(format!(
                "{}probe-{}-{}-{side}",
                core_upd::STAGING_PREFIX,
                std::process::id(),
                nanos()
            ))
        };
        let (a, b) = (name("a"), name("b"));
        let ok = std::fs::create_dir(&a).is_ok()
            && std::fs::create_dir(&b).is_ok()
            && rustix::fs::renameat_with(CWD, &a, CWD, &b, RenameFlags::EXCHANGE).is_ok();
        let _ = std::fs::remove_dir(&a);
        let _ = std::fs::remove_dir(&b);
        ok
    }

    fn nanos() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    }

    /// 명령을 돌린다. `limit`을 넘기면 끝내고 오류
    fn run(program: &Path, args: &[&std::ffi::OsStr], limit: Duration) -> Result<Output, String> {
        let name = program.display();
        let fail = |e: std::io::Error| format!("{name}를 실행하지 못했습니다: {e}");
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(fail)?;
        // 출력이 파이프를 채워 멈추지 않게 따로 읽는다
        fn drain(from: Option<impl Read + Send + 'static>) -> Receiver<Vec<u8>> {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                if let Some(mut from) = from {
                    let _ = from.read_to_end(&mut buf);
                }
                let _ = tx.send(buf);
            });
            rx
        }
        let (stdout, stderr) = (drain(child.stdout.take()), drain(child.stderr.take()));
        let start = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().map_err(fail)? {
                break status;
            }
            if start.elapsed() >= limit {
                stop(&mut child, INT_GRACE);
                log::warn!("업데이트: {name}이(가) {limit:?} 안에 끝나지 않아 끝냈습니다");
                return Err(format!("{name}이(가) 시간 안에 끝나지 않았습니다"));
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        // 명령이 남긴 다른 프로세스가 파이프를 쥐고 있어도 기다리지 않는다
        let read = |rx: Receiver<Vec<u8>>| rx.recv_timeout(Duration::from_secs(2)).unwrap_or_default();
        Ok(Output {
            status,
            stdout: read(stdout),
            stderr: read(stderr),
        })
    }

    /// 먼저 SIGINT로 끝내 보고 안 끝나면 SIGKILL. `hdiutil attach`를 SIGKILL로 끊으면 `diskimages-helper`가
    /// 남고, SIGINT면 스스로 거둔다(#1234)
    pub(super) fn stop(child: &mut std::process::Child, grace: Duration) {
        let pid = rustix::process::Pid::from_child(child);
        if rustix::process::kill_process(pid, rustix::process::Signal::INT).is_ok() {
            let asked = Instant::now();
            while asked.elapsed() < grace {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    /// 성공해야 하는 명령. 실패하면 `what`을 이유로 하고 출력은 로그에 남긴다
    fn must(program: &Path, args: &[&std::ffi::OsStr], what: &str, limit: Duration) -> Result<Output, String> {
        let out = run(program, args, limit)?;
        if out.status.success() {
            return Ok(out);
        }
        log::warn!(
            "업데이트: {what} ({}) {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Err(what.to_string())
    }

    macro_rules! args {
        ($($a:expr),* $(,)?) => { &[$(AsRef::<std::ffi::OsStr>::as_ref(&$a)),*] };
    }

    fn lock(state_dir: &Path) -> Result<Lock, Error> {
        let fail = |e: std::io::Error| Error::Failed(format!("업데이트 잠금을 만들지 못했습니다: {e}"));
        std::fs::create_dir_all(state_dir).map_err(fail)?;
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(state_dir.join(LOCK_FILE))
            .map_err(fail)?;
        match rustix::fs::flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(Lock(file)),
            Err(rustix::io::Errno::WOULDBLOCK) => Err(Error::Busy),
            Err(e) => Err(fail(e.into())),
        }
    }

    /// 묶음의 `Info.plist` 값 하나
    fn plist(tools: &Tools, app: &Path, key: &str) -> Result<String, String> {
        let file = app.join("Contents/Info.plist");
        let out = must(
            &tools.plutil,
            args!["-extract", key, "raw", "-o", "-", file],
            "Info.plist를 읽지 못했습니다",
            tools.limit,
        )?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// 심볼릭 링크가 아닌 진짜 폴더인가
    fn real_dir(path: &Path) -> bool {
        std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
    }

    /// 준비한 사본의 서명·팀·공증·식별자·판
    pub(super) fn verify(tools: &Tools, app: &Path, expected: &str, current: &str) -> Result<(), String> {
        if !real_dir(app) {
            return Err("받은 앱이 없습니다".into());
        }
        let requirement = core_upd::code_requirement();
        must(
            &tools.codesign,
            args!["--verify", "--deep", "--strict", "-R", requirement, app],
            "받은 앱의 서명이 깨비의 것이 아닙니다",
            tools.limit,
        )?;
        let out = run(&tools.spctl, args!["-a", "-t", "exec", "-vv", app], tools.limit)?;
        let text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        if !core_upd::notarized(out.status.success(), &text) {
            log::warn!("업데이트: spctl {} {}", out.status, text.trim());
            return Err("받은 앱의 Apple 공증을 확인하지 못했습니다".into());
        }
        let id = plist(tools, app, "CFBundleIdentifier")?;
        let version = plist(tools, app, "CFBundleShortVersionString")?;
        core_upd::check_staged(&id, &version, expected, current)?;
        let min = plist(tools, app, "LSMinimumSystemVersion").ok();
        let os = must(
            &tools.sw_vers,
            args!["-productVersion"],
            "macOS 판을 읽지 못했습니다",
            tools.limit,
        )?;
        core_upd::check_min_os(min.as_deref(), String::from_utf8_lossy(&os.stdout).trim())
    }

    /// DMG를 `work`에 받아 크기와 sha256을 보고, 안의 앱을 `staging`에 복사해 그 사본을 확인한다
    fn fill(
        tools: &Tools,
        release: &Release,
        current: &str,
        work: &Path,
        staging: &Path,
        progress: &dyn Fn(Stage),
    ) -> Result<(), String> {
        let plan = core_upd::download_plan(release)?;
        progress(Stage::Downloading);
        let dmg = work.join("download.dmg");
        let argv = core_upd::download_curl_argv(&plan, current, &dmg);
        let argv: Vec<&std::ffi::OsStr> = argv.iter().map(AsRef::as_ref).collect();
        // curl은 `--max-time`이 먼저 끊는다
        let curl_limit = Duration::from_secs(660);
        must(&tools.curl, &argv, "새 판을 받지 못했습니다", curl_limit)?;
        progress(Stage::Verifying);
        let size = std::fs::metadata(&dmg)
            .map_err(|e| format!("받은 파일이 없습니다: {e}"))?
            .len();
        let sum = must(
            &tools.shasum,
            args!["-a", "256", dmg],
            "sha256을 계산하지 못했습니다",
            tools.limit,
        )?;
        core_upd::check_download(&plan, size, &String::from_utf8_lossy(&sum.stdout))?;

        let mnt = work.join("mnt");
        std::fs::create_dir(&mnt).map_err(|e| format!("임시 폴더를 만들지 못했습니다: {e}"))?;
        let attached = must(
            &tools.hdiutil,
            args![
                "attach",
                "-readonly",
                "-nobrowse",
                "-noautoopen",
                "-mountpoint",
                mnt,
                dmg
            ],
            "DMG를 열지 못했습니다",
            tools.limit,
        );
        if let Err(why) = attached {
            // 시간 상한에 걸려 끊었어도 붙었을 수 있다
            detach(tools, &mnt);
            return Err(why);
        }
        let source = mnt.join(APP_NAME);
        let copied = if real_dir(&source) {
            must(
                &tools.ditto,
                args![source, staging.join(APP_NAME)],
                "새 앱을 복사하지 못했습니다",
                tools.limit,
            )
            .map(|_| ())
        } else {
            Err("DMG에 Kkaebi.app이 없습니다".into())
        };
        detach(tools, &mnt);
        copied?;
        verify(tools, &staging.join(APP_NAME), &release.version, current)
    }

    fn detach(tools: &Tools, mnt: &Path) {
        let what = "DMG를 꺼내지 못했습니다";
        if must(&tools.hdiutil, args!["detach", mnt], what, tools.limit).is_err() {
            let _ = must(&tools.hdiutil, args!["detach", "-force", mnt], what, tools.limit);
        }
    }

    /// 새 판을 받아 확인까지 한다(막힌다: 스레드에서 부른다). 지금 묶음은 건드리지 않는다
    pub fn prepare(
        tools: &Tools,
        release: &Release,
        current: &str,
        target: &Path,
        state_dir: &Path,
        progress: &dyn Fn(Stage),
    ) -> Result<Prepared, Error> {
        // 받을 수 없는 응답이면 아무것도 만들지 않는다
        core_upd::download_plan(release).map_err(Error::Failed)?;
        let lock = lock(state_dir)?;
        remove_recorded(tools, state_dir);
        let parent = target
            .parent()
            .ok_or_else(|| Error::Failed("앱이 든 폴더를 알 수 없습니다".into()))?;
        let tag = format!("{}-{}", std::process::id(), nanos());
        let staging = parent.join(format!("{}{tag}", core_upd::STAGING_PREFIX));
        let work = tools.work_root.join(format!("{}work-{tag}", core_upd::STAGING_PREFIX));
        let made = make_private(state_dir, &staging).and_then(|()| make_private(state_dir, &work));
        let filled = made.and_then(|()| fill(tools, release, current, &work, &staging, progress));
        // DMG와 붙인 자리는 결과와 상관없이 바로 치운다
        remove_staging(tools, &work);
        if let Err(why) = filled {
            remove_staging(tools, &staging);
            return Err(Error::Failed(why));
        }
        Ok(Prepared {
            target: target.to_path_buf(),
            staging,
            version: release.version.clone(),
            _lock: lock,
        })
    }

    /// 만들기 전에 적어 두고(도중에 끝나도 다음 실행이 치운다) 0700 폴더를 새로 만든다
    fn make_private(state_dir: &Path, dir: &Path) -> Result<(), String> {
        record(state_dir, dir).map_err(|e| format!("준비 폴더를 적지 못했습니다: {e}"))?;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(dir)
            .map_err(|e| format!("준비 폴더를 만들지 못했습니다: {e}"))
    }

    /// 지금 묶음과 준비한 사본을 한 번에 맞바꾼다(`RENAME_SWAP`). 옛 묶음은 준비 폴더에 남고 다음 실행이 지운다.
    /// 그 사이 묶음이 같거나 더 새 판이 됐으면 바꾸지 않는다
    fn swap(tools: &Tools, p: &Prepared, current: &str) -> Result<(), String> {
        if !real_dir(&p.target) {
            return Err("바꿀 앱이 폴더가 아닙니다".into());
        }
        if plist(tools, &p.target, "CFBundleIdentifier")? != core_upd::BUNDLE_ID {
            return Err("바꿀 앱의 식별자가 다릅니다".into());
        }
        let installed = plist(tools, &p.target, "CFBundleShortVersionString")?;
        if !core_upd::is_newer(&p.version, &installed) {
            log::info!("업데이트: 깔린 앱이 이미 {installed}이라 바꾸지 않습니다");
            remove_staging(tools, &p.staging);
            return Ok(());
        }
        let staged = p.staging.join(APP_NAME);
        verify(tools, &staged, &p.version, current)?;
        rustix::fs::renameat_with(CWD, &staged, CWD, &p.target, RenameFlags::EXCHANGE)
            .map_err(|e| format!("앱을 바꾸지 못했습니다: {}", std::io::Error::from(e)))
    }

    /// 교체. 실패하면 전 앱이 그대로이고 이유를 다음 실행에 남긴다
    pub fn apply(tools: &Tools, prepared: Prepared, current: &str, state_dir: &Path) -> Result<(), String> {
        let tools = &Tools {
            limit: tools.limit.min(tools.exit_limit),
            ..tools.clone()
        };
        let result = swap(tools, &prepared, current);
        match &result {
            Ok(()) => log::info!("업데이트: {}을(를) 적용했습니다", prepared.version),
            Err(why) => {
                log::warn!("업데이트를 적용하지 못했습니다: {why}");
                if let Err(e) = std::fs::write(state_dir.join(ERROR_FILE), why) {
                    log::warn!("업데이트 실패 이유를 적지 못했습니다: {e}");
                }
                remove_staging(tools, &prepared.staging);
            }
        }
        result
    }

    /// 쓰지 않게 된 준비물을 지운다
    pub fn discard(tools: &Tools, prepared: Prepared) {
        remove_staging(tools, &prepared.staging);
    }

    /// 지난 실행이 남긴 이유(한 번만)
    pub fn take_error(state_dir: &Path) -> Option<String> {
        let path = state_dir.join(ERROR_FILE);
        let text = std::fs::read_to_string(&path).ok()?;
        let _ = std::fs::remove_file(path);
        Some(bt_render::truncate(&bt_core::proto::printable(text.trim()), 100))
    }

    fn record(state_dir: &Path, staging: &Path) -> std::io::Result<()> {
        let mut f = File::options()
            .create(true)
            .append(true)
            .open(state_dir.join(STAGING_FILE))?;
        writeln!(f, "{}", staging.display())
    }

    /// 지난 준비 폴더(맞바꾼 옛 묶음 포함)를 치운다. 다른 깨비가 업데이트 중이면 두고 간다
    pub fn cleanup(tools: &Tools, state_dir: &Path) {
        if !state_dir.join(STAGING_FILE).exists() {
            return;
        }
        if let Ok(_lock) = lock(state_dir) {
            remove_recorded(tools, state_dir);
        }
    }

    /// 잠금을 든 채 부른다
    fn remove_recorded(tools: &Tools, state_dir: &Path) {
        let file = state_dir.join(STAGING_FILE);
        let Ok(text) = std::fs::read_to_string(&file) else {
            return;
        };
        let left: String = text
            .lines()
            .filter(|l| !remove_staging(tools, Path::new(l)))
            .map(|l| format!("{l}\n"))
            .collect();
        let result = if left.is_empty() {
            std::fs::remove_file(&file)
        } else {
            std::fs::write(&file, left)
        };
        if let Err(e) = result {
            log::debug!("업데이트 준비 폴더 기록을 고치지 못했습니다: {e}");
        }
    }

    /// 곧 지울 사본을 LaunchServices의 앱 목록에서 뺀다(#1233). 식별자가 설치한 앱과 같아, 남으면 `open -b`와
    /// 기본 앱 선택에 낄 수 있다. 못 빼도 업데이트와 정리는 이어 간다. 주 스레드에서도 불려 짧은 상한을 쓴다
    fn unregister(tools: &Tools, app: &Path) {
        if !real_dir(app) || !tools.lsregister.exists() {
            return;
        }
        let limit = tools.limit.min(tools.exit_limit);
        let why = match run(&tools.lsregister, args!["-u", app], limit) {
            Ok(out) if out.status.success() => return,
            Ok(out) => format!("{} {}", out.status, String::from_utf8_lossy(&out.stderr).trim()),
            Err(why) => why,
        };
        log::warn!("업데이트: 준비 폴더의 앱을 앱 목록에서 빼지 못했습니다: {why}");
    }

    /// 우리가 만든 준비 폴더 하나를 지운다. 이름이 다르거나, 심볼릭 링크이거나, 남의 것이면 건드리지 않는다.
    /// 기록에서 빼도 되면 `true`
    fn remove_staging(tools: &Tools, staging: &Path) -> bool {
        let ours = staging.is_absolute()
            && staging
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(core_upd::STAGING_PREFIX));
        if !ours {
            return true;
        }
        let meta = match std::fs::symlink_metadata(staging) {
            Ok(m) => m,
            Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
        };
        if !meta.is_dir() || meta.uid() != rustix::process::geteuid().as_raw() {
            return true;
        }
        // 도중에 끝난 실행이 DMG를 연 채 남겼을 수 있다. 꺼내지 못하면 다음에 다시
        let mnt = staging.join("mnt");
        let mounted = || std::fs::symlink_metadata(&mnt).is_ok_and(|m| m.dev() != meta.dev());
        if mounted() {
            detach(tools, &mnt);
            if mounted() {
                return false;
            }
        }
        unregister(tools, &staging.join(APP_NAME));
        match std::fs::remove_dir_all(staging) {
            Ok(()) => true,
            Err(e) => {
                log::warn!("업데이트 준비 폴더를 지우지 못했습니다: {e}");
                false
            }
        }
    }
}

/// macOS·리눅스 밖에는 직접 교체가 없다(설치 방법이 `Direct`가 되지 않는다)
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod other {
    use super::*;

    pub fn writable(_: &Path) -> bool {
        false
    }
    pub fn swappable(_: &Path) -> bool {
        false
    }
    pub fn prepare(_: &Tools, _: &Release, _: &str, _: &Path, _: &Path, _: &dyn Fn(Stage)) -> Result<Prepared, Error> {
        Err(Error::Failed("이 운영체제에서는 직접 설치하지 않습니다".into()))
    }
    pub fn apply(_: &Tools, _: Prepared, _: &str, _: &Path) -> Result<(), String> {
        Ok(())
    }
    pub fn discard(_: &Tools, _: Prepared) {}
    pub fn cleanup(_: &Tools, _: &Path) {}
    pub fn take_error(_: &Path) -> Option<String> {
        None
    }
}
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub use other::{apply, cleanup, discard, prepare, swappable, take_error, writable};

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const CURRENT: &str = "0.127.2";
    const NEW: &str = "0.128.0";

    /// `/bin/sh` 가짜 명령과 임시 "Applications" 폴더. 서명은 `Contents/sig`(팀 ID), 공증 없음은 `Contents/unnotarized`
    struct Fix {
        root: PathBuf,
        tools: Tools,
        target: PathBuf,
        state: PathBuf,
    }

    impl Drop for Fix {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(self.root.join("apps"), std::fs::Permissions::from_mode(0o755));
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn make_app(app: &Path, version: &str, team: Option<&str>) {
        let _ = std::fs::remove_dir_all(app);
        std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        std::fs::write(app.join("Contents/MacOS/kkaebi"), version).unwrap();
        std::fs::write(
            app.join("Contents/Info.plist"),
            format!("CFBundleIdentifier=com.dj258255.kkaebi\nCFBundleShortVersionString={version}\n"),
        )
        .unwrap();
        if let Some(team) = team {
            std::fs::write(app.join("Contents/sig"), team).unwrap();
        }
    }

    fn script(path: &Path, body: &str) {
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn fix(tag: &str) -> Fix {
        let root = std::env::temp_dir().join(format!("bt-selfupdate-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(root.join("apps")).unwrap();
        let r = root.display().to_string();
        std::fs::write(root.join("release.dmg"), "가짜 DMG").unwrap();
        make_app(&root.join("dmg/Kkaebi.app"), NEW, Some("KR8RWBD6SY"));
        let target = root.join("apps/Kkaebi.app");
        make_app(&target, CURRENT, Some("KR8RWBD6SY"));
        script(
            &bin.join("curl"),
            &format!(
                "echo curl >> '{r}/calls'\nwhile [ $# -gt 1 ]; do [ \"$1\" = -o ] && out=\"$2\"; shift; done\ncp '{r}/release.dmg' \"$out\""
            ),
        );
        script(
            &bin.join("hdiutil"),
            &format!("if [ \"$1\" = attach ]; then cp -R '{r}/dmg/.' \"$6\"; else rm -rf \"$2\"/*; fi"),
        );
        script(&bin.join("ditto"), "cp -R \"$1\" \"$2\"");
        // $5는 요구 글, $6은 앱
        script(
            &bin.join("codesign"),
            "[ -f \"$6/Contents/sig\" ] || exit 1\ncase \"$5\" in *\"subject.OU] = \\\"$(cat \"$6/Contents/sig\")\\\"\"*) exit 0;; esac\nexit 3",
        );
        script(
            &bin.join("spctl"),
            "[ -f \"$5/Contents/unnotarized\" ] && { echo 'source=Developer ID' >&2; exit 3; }\necho 'source=Notarized Developer ID' >&2",
        );
        // 없는 키는 진짜 plutil처럼 실패한다
        script(
            &bin.join("plutil"),
            "grep -q \"^$2=\" \"$6\" || exit 1\ngrep \"^$2=\" \"$6\" | cut -d= -f2",
        );
        script(&bin.join("sw_vers"), "echo 15.1");
        // 부를 때의 인자와 그 앱의 판(지운 뒤면 `없음`)을 적는다
        script(
            &bin.join("lsregister"),
            &format!(
                "echo \"$1 $2 $(cat \"$2/Contents/MacOS/kkaebi\" 2>/dev/null || echo 없음)\" >> '{r}/unregistered'"
            ),
        );
        std::fs::create_dir_all(root.join("tmp")).unwrap();
        let tools = Tools {
            curl: bin.join("curl"),
            hdiutil: bin.join("hdiutil"),
            ditto: bin.join("ditto"),
            codesign: bin.join("codesign"),
            spctl: bin.join("spctl"),
            plutil: bin.join("plutil"),
            shasum: "/usr/bin/shasum".into(),
            sw_vers: bin.join("sw_vers"),
            lsregister: bin.join("lsregister"),
            work_root: root.join("tmp"),
            limit: Duration::from_secs(30),
            exit_limit: Duration::from_secs(30),
        };
        let state = root.join("state");
        Fix {
            root,
            tools,
            target,
            state,
        }
    }

    impl Fix {
        fn release(&self) -> Release {
            let dmg = self.root.join("release.dmg");
            let out = std::process::Command::new("/usr/bin/shasum")
                .args(["-a", "256"])
                .arg(&dmg)
                .output()
                .unwrap();
            let sum = String::from_utf8_lossy(&out.stdout)[..64].to_string();
            Release {
                version: NEW.into(),
                published_at: String::new(),
                html_url: String::new(),
                size: Some(std::fs::metadata(dmg).unwrap().len()),
                url: Some(format!(
                    "https://github.com/ai-workkit/kkaebi/releases/download/v{NEW}/Kkaebi-{NEW}.dmg"
                )),
                digest: Some(format!("sha256:{sum}")),
            }
        }

        fn prepare(&self, release: &Release) -> Result<Prepared, Error> {
            prepare(&self.tools, release, CURRENT, &self.target, &self.state, &|_| {})
        }

        fn installed(&self) -> String {
            std::fs::read_to_string(self.target.join("Contents/MacOS/kkaebi")).unwrap()
        }

        /// "Applications" 폴더에 남은 준비 폴더
        fn leftovers(&self) -> Vec<String> {
            std::fs::read_dir(self.root.join("apps"))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| n != "Kkaebi.app")
                .collect()
        }

        /// 준비가 실패하고, 전 앱이 그대로이며, 남은 것이 없다
        fn rejected(&self, release: &Release, why: &str) {
            let err = self.prepare(release).expect_err("설치하면 안 된다");
            assert!(err.message().contains(why), "{err:?}");
            assert_eq!(self.installed(), CURRENT);
            assert!(self.leftovers().is_empty(), "{:?}", self.leftovers());
            self.no_work_left();
        }

        /// 가짜 `lsregister`가 받은 부름을 꺼낸다: 준비 폴더 이름의 번호는 뺀 `(인자, 그때 있던 앱의 판)`
        fn unregistered(&self) -> Vec<(String, String)> {
            let log = self.root.join("unregistered");
            let text = std::fs::read_to_string(&log).unwrap_or_default();
            let _ = std::fs::remove_file(log);
            let apps = self.root.join("apps").display().to_string();
            text.lines()
                .map(|l| {
                    let (args, version) = l.rsplit_once(' ').unwrap();
                    let (head, rest) = args.split_once(".kkaebi-update-").unwrap();
                    let app = rest.split_once('/').unwrap().1;
                    (format!("{}<준비>/{app}", head.replace(&apps, "<apps>")), version.into())
                })
                .collect()
        }

        fn no_work_left(&self) {
            assert_eq!(std::fs::read_dir(self.root.join("tmp")).unwrap().count(), 0);
        }
    }

    #[test]
    fn 받아_확인하고_맞바꾼_뒤_다음_실행이_옛_묶음을_지운다() {
        let f = fix("ok");
        let stages = std::cell::RefCell::new(Vec::new());
        let p = prepare(&f.tools, &f.release(), CURRENT, &f.target, &f.state, &|s| {
            stages.borrow_mut().push(s)
        })
        .unwrap();
        assert_eq!(*stages.borrow(), [Stage::Downloading, Stage::Verifying]);
        assert_eq!(f.installed(), CURRENT, "준비만으로는 바꾸지 않는다");
        f.no_work_left();
        let mode = std::fs::metadata(&p.staging).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        apply(&f.tools, p, CURRENT, &f.state).unwrap();
        assert_eq!(f.installed(), NEW);
        assert_eq!(f.leftovers().len(), 1, "옛 묶음은 새 앱이 켜진 뒤 지운다");
        cleanup(&f.tools, &f.state);
        assert!(f.leftovers().is_empty());
        assert_eq!(take_error(&f.state), None);
    }

    #[test]
    fn 준비_폴더를_지우기_전에_그_안의_앱만_등록을_푼다() {
        let f = fix("unregister");
        let once = |version: &str| vec![("-u <apps>/<준비>/Kkaebi.app".to_string(), version.to_string())];

        // 받은 앱이 확인에서 떨어졌다
        make_app(&f.root.join("dmg/Kkaebi.app"), NEW, None);
        f.rejected(&f.release(), "서명");
        assert_eq!(f.unregistered(), once(NEW));
        make_app(&f.root.join("dmg/Kkaebi.app"), NEW, Some("KR8RWBD6SY"));

        // 준비물을 버린다
        let p = f.prepare(&f.release()).unwrap();
        assert_eq!(f.unregistered(), [], "교체를 기다리는 사본은 아직 지우지 않는다");
        discard(&f.tools, p);
        assert_eq!(f.unregistered(), once(NEW));

        // 교체 직전 확인에서 떨어졌다
        let p = f.prepare(&f.release()).unwrap();
        std::fs::write(p.staging.join("Kkaebi.app/Contents/sig"), "ZZZZZZZZZZ").unwrap();
        apply(&f.tools, p, CURRENT, &f.state).unwrap_err();
        assert_eq!(f.unregistered(), once(NEW));

        // 맞바꾼 뒤에는 준비 폴더에 옛 묶음이 있고, 다음 실행이 지운다
        let p = f.prepare(&f.release()).unwrap();
        apply(&f.tools, p, CURRENT, &f.state).unwrap();
        assert_eq!(f.unregistered(), []);
        cleanup(&f.tools, &f.state);
        assert_eq!(f.unregistered(), once(CURRENT));
        assert_eq!(f.installed(), NEW);
        assert!(f.leftovers().is_empty());
    }

    #[test]
    fn 등록을_풀지_못해도_준비_폴더는_지운다() {
        let mut f = fix("unregister-fail");
        script(&f.tools.lsregister, "exit 1");
        discard(&f.tools, f.prepare(&f.release()).unwrap());
        assert!(f.leftovers().is_empty());

        // 멈추면 끝낼 때의 짧은 상한에서 끊는다. 끊지 않으면 끝까지 돌아 `waited`가 생긴다
        let p = f.prepare(&f.release()).unwrap();
        f.tools.limit = Duration::from_secs(600);
        f.tools.exit_limit = Duration::from_secs(1);
        let r = f.root.display().to_string();
        script(&f.tools.lsregister, &format!("sleep 20; echo > '{r}/waited'"));
        discard(&f.tools, p);
        assert!(f.leftovers().is_empty());
        assert!(!f.root.join("waited").exists(), "상한에서 끊지 않았다");

        // 도구가 없는 판
        f.tools.exit_limit = Duration::from_secs(30);
        let p = f.prepare(&f.release()).unwrap();
        std::fs::remove_file(&f.tools.lsregister).unwrap();
        discard(&f.tools, p);
        assert!(f.leftovers().is_empty());
    }

    #[test]
    fn 다른_팀_서명과_서명_없음과_공증_없음은_설치하지_않는다() {
        let f = fix("sig");
        let inside = f.root.join("dmg/Kkaebi.app");
        make_app(&inside, NEW, Some("ZZZZZZZZZZ"));
        f.rejected(&f.release(), "서명");
        make_app(&inside, NEW, None);
        f.rejected(&f.release(), "서명");
        make_app(&inside, NEW, Some("KR8RWBD6SY"));
        std::fs::write(inside.join("Contents/unnotarized"), "").unwrap();
        f.rejected(&f.release(), "공증");
    }

    #[test]
    fn digest와_크기와_주소가_어긋나면_설치하지_않는다() {
        let f = fix("digest");
        let ok = f.release();
        f.rejected(
            &Release {
                digest: Some(format!("sha256:{}", "0".repeat(64))),
                ..ok.clone()
            },
            "sha256",
        );
        f.rejected(
            &Release {
                size: Some(1),
                ..ok.clone()
            },
            "크기",
        );
        std::fs::remove_file(f.root.join("calls")).unwrap();
        f.rejected(
            &Release {
                digest: None,
                ..ok.clone()
            },
            "sha256",
        );
        f.rejected(
            &Release {
                url: Some("https://evil.example/Kkaebi-0.128.0.dmg".into()),
                ..ok
            },
            "주소",
        );
        assert!(!f.root.join("calls").exists(), "받지도 않는다");
    }

    #[test]
    fn 같은_판_낮은_판_알린_판과_다른_판은_설치하지_않는다() {
        let f = fix("version");
        let inside = f.root.join("dmg/Kkaebi.app");
        for v in [CURRENT, "0.127.0", "0.129.0"] {
            make_app(&inside, v, Some("KR8RWBD6SY"));
            f.rejected(&f.release(), "판");
        }
        // 응답과 앱의 판이 서로 맞아도 지금 판 이하면 설치하지 않는다
        for v in [CURRENT, "0.127.0"] {
            make_app(&inside, v, Some("KR8RWBD6SY"));
            let release = Release {
                version: v.into(),
                url: Some(format!(
                    "https://github.com/ai-workkit/kkaebi/releases/download/v{v}/Kkaebi-{v}.dmg"
                )),
                ..f.release()
            };
            f.rejected(&release, "새 판이 아닙니다");
        }
    }

    #[test]
    fn 받다가_끊기면_전_앱이_그대로다() {
        let f = fix("interrupt");
        script(
            &f.tools.curl,
            "while [ $# -gt 1 ]; do [ \"$1\" = -o ] && out=\"$2\"; shift; done\nprintf x > \"$out\"\nexit 18",
        );
        f.rejected(&f.release(), "받지 못했습니다");
    }

    #[test]
    fn 교체가_실패하면_전_앱이_그대로이고_이유가_다음_실행에_남는다() {
        let f = fix("swapfail");
        let p = f.prepare(&f.release()).unwrap();
        let apps = f.root.join("apps");
        std::fs::set_permissions(&apps, std::fs::Permissions::from_mode(0o555)).unwrap();
        let err = apply(&f.tools, p, CURRENT, &f.state).unwrap_err();
        std::fs::set_permissions(&apps, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(err.contains("바꾸지 못했습니다"), "{err}");
        assert_eq!(f.installed(), CURRENT);
        assert!(take_error(&f.state).unwrap().contains("바꾸지 못했습니다"));
        assert_eq!(take_error(&f.state), None, "한 번만 알린다");
        cleanup(&f.tools, &f.state);
        assert!(f.leftovers().is_empty());
    }

    #[test]
    fn 준비한_사본이_그_뒤에_바뀌면_교체하지_않는다() {
        let f = fix("tamper");
        let p = f.prepare(&f.release()).unwrap();
        std::fs::write(p.staging.join("Kkaebi.app/Contents/sig"), "ZZZZZZZZZZ").unwrap();
        assert!(apply(&f.tools, p, CURRENT, &f.state).unwrap_err().contains("서명"));
        assert_eq!(f.installed(), CURRENT);
    }

    #[test]
    fn 그_사이_더_새_판이_깔렸거나_대상이_링크면_덮지_않는다() {
        let f = fix("newer");
        let p = f.prepare(&f.release()).unwrap();
        make_app(&f.target, "0.130.0", Some("KR8RWBD6SY"));
        apply(&f.tools, p, CURRENT, &f.state).unwrap();
        assert_eq!(f.installed(), "0.130.0");
        assert!(f.leftovers().is_empty());

        make_app(&f.target, CURRENT, Some("KR8RWBD6SY"));
        let p = f.prepare(&f.release()).unwrap();
        let real = f.root.join("real.app");
        std::fs::rename(&f.target, &real).unwrap();
        std::os::unix::fs::symlink(&real, &f.target).unwrap();
        assert!(apply(&f.tools, p, CURRENT, &f.state).is_err());
        assert!(std::fs::symlink_metadata(&f.target).unwrap().is_symlink());
        assert_eq!(f.installed(), CURRENT);
    }

    #[test]
    fn 두_번_동시에_누르면_하나만_진행한다() {
        let f = fix("twice");
        let first = f.prepare(&f.release()).unwrap();
        assert_eq!(f.prepare(&f.release()).unwrap_err(), Error::Busy);
        cleanup(&f.tools, &f.state);
        assert!(first.staging.is_dir(), "준비 중인 폴더는 다른 쪽이 지우지 않는다");
        discard(&f.tools, first);
        assert!(f.prepare(&f.release()).is_ok());
    }

    #[test]
    fn 띄운_명령이_잠금_파일을_물고_있어도_놓으면_풀린다() {
        let f = fix("inherit");
        let first = f.prepare(&f.release()).unwrap();
        // fork와 exec 사이의 자식이 든 것과 같은, 같은 열린 파일의 다른 서술자
        let _inherited = first._lock.0.try_clone().unwrap();
        discard(&f.tools, first);
        assert!(f.prepare(&f.release()).is_ok());
    }

    #[test]
    fn 정리는_링크를_따라가지_않고_우리_이름만_지운다() {
        let f = fix("cleanup");
        let victim = f.root.join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("keep"), "").unwrap();
        let link = f.root.join("apps/.kkaebi-update-1-1");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        std::fs::create_dir_all(&f.state).unwrap();
        std::fs::write(
            f.state.join("update-staging"),
            format!("{}\n{}\nrelative/.kkaebi-update-x\n", link.display(), victim.display()),
        )
        .unwrap();
        cleanup(&f.tools, &f.state);
        assert!(victim.join("keep").exists());
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert!(!f.state.join("update-staging").exists());
    }

    #[test]
    fn dmg는_앱_옆이_아니라_임시_폴더에_받아_붙인다() {
        let f = fix("workdir");
        let r = f.root.display().to_string();
        script(
            &f.tools.hdiutil,
            &format!(
                "if [ \"$1\" = attach ]; then echo \"$6 $7\" > '{r}/mounted'; cp -R '{r}/dmg/.' \"$6\"; else rm -rf \"$2\"/*; fi"
            ),
        );
        let p = f.prepare(&f.release()).unwrap();
        let seen = std::fs::read_to_string(f.root.join("mounted")).unwrap();
        let inside = f.root.join("tmp").display().to_string();
        assert!(seen.split(' ').all(|path| path.starts_with(&inside)), "{seen}");
        discard(&f.tools, p);
    }

    #[test]
    fn 새_앱이_더_높은_macos를_요구하면_설치하지_않는다() {
        let f = fix("minos");
        let plist = f.root.join("dmg/Kkaebi.app/Contents/Info.plist");
        let base = std::fs::read_to_string(&plist).unwrap();
        std::fs::write(&plist, format!("{base}LSMinimumSystemVersion=16.0\n")).unwrap();
        f.rejected(&f.release(), "macOS 16.0 이상");
        std::fs::write(&plist, format!("{base}LSMinimumSystemVersion=14.0\n")).unwrap();
        assert!(f.prepare(&f.release()).is_ok());
    }

    // 아래 두 시험은 시계가 아니라 결과로 가른다: 상한에서 끊지 않으면 `sleep`이 성공해 그 오류가 나지 않는다.
    // 새로 쓴 스크립트의 첫 실행은 바쁜 컴퓨터에서 몇 초가 걸린다. 다른 가짜 명령이 상한에 먼저 걸리지 않게
    // 넉넉한 상한으로 한 번 돌려 둔 뒤 대상만 바꾸고 상한을 줄인다
    #[test]
    fn 확인_명령이_멈추면_시간_상한에서_끊고_전_앱을_둔다() {
        for tool in ["codesign", "spctl"] {
            let mut f = fix(&format!("hang-{tool}"));
            discard(&f.tools, f.prepare(&f.release()).unwrap());
            f.tools.limit = Duration::from_secs(8);
            script(&f.root.join("bin").join(tool), "exec sleep 120");
            f.rejected(&f.release(), &format!("{tool}이(가) 시간 안에"));
        }
        // 교체 직전 확인이 멈춰도 바꾸지 않는다
        let mut f = fix("hang-apply");
        let p = f.prepare(&f.release()).unwrap();
        f.tools.limit = Duration::from_secs(8);
        script(&f.tools.codesign, "exec sleep 120");
        let why = apply(&f.tools, p, CURRENT, &f.state).unwrap_err();
        assert!(why.contains("codesign이(가) 시간 안에"), "{why}");
        assert_eq!(f.installed(), CURRENT);
    }

    #[test]
    fn 끝낼_때는_더_짧은_상한으로_끊는다() {
        assert_eq!(Tools::system().exit_limit, Duration::from_secs(15));
        let mut f = fix("exit-limit");
        let p = f.prepare(&f.release()).unwrap();
        // 받는 동안의 상한은 `sleep`보다 길게 둔다: 끊겼다면 끝낼 때의 상한이 끊은 것이다
        f.tools.limit = Duration::from_secs(600);
        f.tools.exit_limit = Duration::from_secs(8);
        script(&f.tools.codesign, "exec sleep 120");
        let why = apply(&f.tools, p, CURRENT, &f.state).unwrap_err();
        assert!(why.contains("codesign이(가) 시간 안에"), "{why}");
        assert_eq!(f.installed(), CURRENT);
    }

    /// 신호를 `on_int`로 다루는 명령을 띄우고, 다룰 준비가 됐다는 표시가 생긴 뒤에 돌려준다. `sh`는 SIGINT를
    /// 무시한 채 뜨면 `trap`을 걸 수 없어 `perl`로 쓴다
    fn ready_child(tag: &str, on_int: &str) -> std::process::Child {
        let dir = std::env::temp_dir().join(format!("bt-selfupdate-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (tool, ready) = (dir.join("tool"), dir.join("ready"));
        std::fs::write(
            &tool,
            format!(
                "#!/usr/bin/perl\n$SIG{{INT}} = {on_int};\nopen(my $f, '>', $ARGV[0]) or die; close $f;\nsleep 120;\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut child = std::process::Command::new(&tool).arg(&ready).spawn().unwrap();
        while !ready.exists() {
            assert!(child.try_wait().unwrap().is_none(), "준비 전에 끝났다");
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = std::fs::remove_dir_all(&dir);
        child
    }

    #[test]
    fn 상한에서는_sigint를_먼저_보내고_무시하면_끊는다() {
        use std::os::unix::process::ExitStatusExt;
        let mut child = ready_child("int", "sub { exit 42 }");
        imp::stop(&mut child, Duration::from_secs(60));
        assert_eq!(child.wait().unwrap().code(), Some(42), "SIGINT를 받지 못했다");
        let mut child = ready_child("int-ignored", "'IGNORE'");
        imp::stop(&mut child, Duration::from_secs(1));
        assert_eq!(child.wait().unwrap().signal(), Some(9));
    }

    #[test]
    fn 맞바꾸기를_해_보고_흔적을_남기지_않는다() {
        let f = fix("probe");
        assert!(swappable(&f.root.join("apps")));
        assert!(!swappable(&f.root.join("없는 폴더")));
        assert!(f.leftovers().is_empty());
    }

    /// 진짜 `codesign`: 서명이 없거나 임시 서명한 앱은 서명 요구를 통과하지 못한다
    #[test]
    #[cfg(target_os = "macos")]
    fn 진짜_codesign은_임시_서명과_서명_없음을_거절한다() {
        let f = fix("adhoc");
        let app = f.root.join("adhoc/Kkaebi.app");
        std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        std::fs::copy("/bin/echo", app.join("Contents/MacOS/kkaebi")).unwrap();
        std::fs::write(
            app.join("Contents/Info.plist"),
            format!(
                "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict>\
                 <key>CFBundleIdentifier</key><string>com.dj258255.kkaebi</string>\
                 <key>CFBundleExecutable</key><string>kkaebi</string>\
                 <key>CFBundlePackageType</key><string>APPL</string>\
                 <key>CFBundleShortVersionString</key><string>{NEW}</string></dict></plist>"
            ),
        )
        .unwrap();
        let tools = Tools::system();
        let check = || imp::verify(&tools, &app, NEW, CURRENT).unwrap_err();
        assert!(check().contains("서명"));
        let signed = std::process::Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(&app)
            .status()
            .unwrap();
        assert!(signed.success());
        assert!(check().contains("서명"));
    }
}
