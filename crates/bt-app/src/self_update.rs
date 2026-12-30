//! 앱 묶음 직접 교체(#1231, ADR-127): DMG를 받아 확인하고, 같은 볼륨의 준비 폴더에 둔 사본과 지금 묶음을
//! 한 번에 맞바꾼다. 판정은 `bt_core::update`(순수), 여기는 명령 실행과 파일이다.
//!
//! - 설치하는 것은 우리 팀이 Developer ID로 서명하고 Apple이 공증한 더 새 판뿐이다. 이 확인을 끄는 환경 변수나 설정은 없다
//! - quarantine 표시를 지우거나 Gatekeeper를 끄지 않는다
//! - 실패하면 지금 묶음은 그대로다. 지우는 것은 우리가 만들어 적어 둔 준비 폴더뿐이다
// 윈도우 등에서는 아래 `other`의 빈 함수만 쓰인다
#![cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code, unused_imports))]

use std::path::{Path, PathBuf};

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
    /// 열린 파일이 닫히면 잠금이 풀린다
    _lock: std::fs::File,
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
pub use imp::{apply, cleanup, discard, prepare, take_error, writable};

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod imp {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    use std::process::{Command, Output, Stdio};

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

    fn run(program: &Path, args: &[&std::ffi::OsStr]) -> Result<Output, String> {
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("{}를 실행하지 못했습니다: {e}", program.display()))
    }

    /// 성공해야 하는 명령. 실패하면 `what`을 이유로 하고 출력은 로그에 남긴다
    fn must(program: &Path, args: &[&std::ffi::OsStr], what: &str) -> Result<Output, String> {
        let out = run(program, args)?;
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

    fn lock(state_dir: &Path) -> Result<File, Error> {
        let fail = |e: std::io::Error| Error::Failed(format!("업데이트 잠금을 만들지 못했습니다: {e}"));
        std::fs::create_dir_all(state_dir).map_err(fail)?;
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(state_dir.join(LOCK_FILE))
            .map_err(fail)?;
        match rustix::fs::flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(file),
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
        )?;
        let out = run(&tools.spctl, args!["-a", "-t", "exec", "-vv", app])?;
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
        core_upd::check_staged(&id, &version, expected, current)
    }

    /// DMG를 `staging`에 받아 크기와 sha256을 보고, 안의 앱을 `staging`에 복사해 그 사본을 확인한다
    fn fill(
        tools: &Tools,
        release: &Release,
        current: &str,
        staging: &Path,
        progress: &dyn Fn(Stage),
    ) -> Result<(), String> {
        let plan = core_upd::download_plan(release)?;
        progress(Stage::Downloading);
        let dmg = staging.join("download.dmg");
        let argv = core_upd::download_curl_argv(&plan, current, &dmg);
        let argv: Vec<&std::ffi::OsStr> = argv.iter().map(AsRef::as_ref).collect();
        must(&tools.curl, &argv, "새 판을 받지 못했습니다")?;
        progress(Stage::Verifying);
        let size = std::fs::metadata(&dmg)
            .map_err(|e| format!("받은 파일이 없습니다: {e}"))?
            .len();
        let sum = must(&tools.shasum, args!["-a", "256", dmg], "sha256을 계산하지 못했습니다")?;
        core_upd::check_download(&plan, size, &String::from_utf8_lossy(&sum.stdout))?;

        let mnt = staging.join("mnt");
        std::fs::create_dir(&mnt).map_err(|e| format!("준비 폴더를 만들지 못했습니다: {e}"))?;
        must(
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
        )?;
        let source = mnt.join(APP_NAME);
        let copied = if real_dir(&source) {
            must(
                &tools.ditto,
                args![source, staging.join(APP_NAME)],
                "새 앱을 복사하지 못했습니다",
            )
            .map(|_| ())
        } else {
            Err("DMG에 Kkaebi.app이 없습니다".into())
        };
        detach(tools, &mnt);
        copied?;
        let _ = std::fs::remove_file(&dmg);
        verify(tools, &staging.join(APP_NAME), &release.version, current)
    }

    fn detach(tools: &Tools, mnt: &Path) {
        if must(&tools.hdiutil, args!["detach", mnt], "DMG를 꺼내지 못했습니다").is_err() {
            let _ = must(
                &tools.hdiutil,
                args!["detach", "-force", mnt],
                "DMG를 꺼내지 못했습니다",
            );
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
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let staging = parent.join(format!("{}{}-{nanos}", core_upd::STAGING_PREFIX, std::process::id()));
        // 만들기 전에 적는다: 도중에 끝나도 다음 실행이 치운다
        record(state_dir, &staging).map_err(|e| Error::Failed(format!("준비 폴더를 적지 못했습니다: {e}")))?;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&staging)
            .map_err(|e| Error::Failed(format!("준비 폴더를 만들지 못했습니다: {e}")))?;
        if let Err(why) = fill(tools, release, current, &staging, progress) {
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
pub use other::{apply, cleanup, discard, prepare, take_error, writable};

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
        script(&bin.join("plutil"), "grep \"^$2=\" \"$6\" | cut -d= -f2");
        let tools = Tools {
            curl: bin.join("curl"),
            hdiutil: bin.join("hdiutil"),
            ditto: bin.join("ditto"),
            codesign: bin.join("codesign"),
            spctl: bin.join("spctl"),
            plutil: bin.join("plutil"),
            shasum: "/usr/bin/shasum".into(),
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
