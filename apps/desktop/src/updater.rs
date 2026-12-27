//! Updates are disabled in Shemu builds.
//!
//! This fork must never check, download, or install a release from the upstream
//! Fern repository (`atabits/fern`): doing so would replace Shemu — with all of
//! its changes — by upstream Fern. Until Shemu has its own update channel, the
//! updater is inert: no network check, no download, no install, and Settings
//! says so honestly instead of offering a check that cannot be trusted.
//!
//! The only remaining work is cleanup: removing a previously staged download
//! and the `.old` copy a past update left behind.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use fern_core::Store;
use gpui::{App, AppContext as _, Context, Entity, Global};

use crate::release_notes::ReleaseNotes;

/// Kept so a stored "on" from an upstream build can be forced back to "off".
const SETTING: &str = "auto_update";

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Status {
    /// Updates are disabled in this build; see the module docs.
    #[default]
    Disabled,
    Idle,
    Checking,
    UpToDate,
    Downloading(String),
    Ready(Rc<ReleaseNotes>),
    Available(Rc<ReleaseNotes>),
    Failed(String),
}

pub struct Updater {
    store: Rc<Store>,
    status: Status,
}

struct GlobalUpdater(Entity<Updater>);

impl Global for GlobalUpdater {}

/// Kept for API compatibility with the main window; never invoked while
/// updates are disabled.
#[allow(dead_code)]
struct BeforeRestartHook(Rc<dyn Fn(&mut App)>);

impl Global for BeforeRestartHook {}

pub fn set_before_restart_hook(hook: impl Fn(&mut App) + 'static, cx: &mut App) {
    cx.set_global(BeforeRestartHook(Rc::new(hook)));
}

/// Registers the (disabled) updater and cleans up anything a previous
/// upstream update staged. Starts no checks.
pub fn init(store: Rc<Store>, cx: &mut App) {
    if let Some(install) = Install::current() {
        let bg = cx.background_executor().clone();
        cx.background_executor()
            .spawn(async move {
                install.clean_up_async(&bg).await;
            })
            .detach();
    }
    // A stored "on" must not survive into a build that cannot update safely.
    if store.setting(SETTING).ok().flatten().as_deref() == Some("on") {
        store.set_setting(SETTING, "off").ok();
    }
    let updater = cx.new(|_| Updater {
        store,
        status: Status::Disabled,
    });
    cx.set_global(GlobalUpdater(updater));
}

pub fn updater(cx: &App) -> Option<Entity<Updater>> {
    cx.try_global::<GlobalUpdater>().map(|global| global.0.clone())
}

impl Updater {
    /// The Updates section is shown (saying updates are disabled) in every
    /// build, so the state is never silently hidden.
    pub fn supported(&self) -> bool {
        true
    }

    pub fn status(&self) -> &Status {
        &self.status
    }

    pub fn automatic(&self) -> bool {
        false
    }

    /// Automatic checks cannot be enabled while updates are disabled.
    pub fn set_automatic(&mut self, _on: bool, cx: &mut Context<Self>) {
        if let Err(err) = self.store.set_setting(SETTING, "off") {
            desktop_common::logging::log_error(
                "updater",
                format!("failed to save the update setting: {err:#}"),
            );
        }
        self.status = Status::Disabled;
        cx.notify();
    }

    /// No-op: this build never checks any release feed.
    pub fn check(&mut self, cx: &mut Context<Self>) {
        self.status = Status::Disabled;
        cx.notify();
    }

    /// No-op: nothing is ever downloaded, so there is nothing to install.
    pub fn restart_to_update(&mut self, cx: &mut Context<Self>) {
        self.status = Status::Disabled;
        cx.notify();
    }
}

/// How this copy was installed; only used to clean up after past updates.
#[derive(Clone, Debug, PartialEq)]
enum Install {
    WindowsPortable(PathBuf),
    MacApp(PathBuf),
    Other,
}

impl Install {
    fn current() -> Option<Self> {
        if cfg!(debug_assertions) || desktop_common::is_dev_state() {
            return None;
        }
        let exe = std::env::current_exe().ok()?;
        if cfg!(windows) {
            if exe.parent()?.join("unins000.exe").exists() {
                return Some(Install::Other);
            }
            return Some(Install::WindowsPortable(exe));
        }
        if cfg!(target_os = "macos") {
            let app = crate::portable::mac_bundle(&exe)?;
            return Some(Install::MacApp(app.to_owned()));
        }
        Some(Install::Other)
    }

    /// Removes what a previous update left behind, retrying briefly on
    /// Windows Portable while the previous process finishes exiting.
    async fn clean_up_async(&self, bg: &gpui::BackgroundExecutor) {
        if let Ok(dir) = updates_dir() {
            std::fs::remove_dir_all(dir).ok();
        }
        match self {
            Install::WindowsPortable(exe) => {
                let old = old_path(exe);
                for attempt in 0..12 {
                    match std::fs::remove_file(&old) {
                        Ok(()) => break,
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
                        Err(_) if attempt < 11 => bg.timer(Duration::from_millis(250)).await,
                        Err(_) => break,
                    }
                }
            }
            Install::MacApp(app) => {
                let old = old_path(app);
                if !crate::portable::has_legacy_mac_profile(&old) {
                    std::fs::remove_dir_all(old).ok();
                }
            }
            Install::Other => {}
        }
    }
}

/// `<path>.old`, where a replaced version waited to be removed.
fn old_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(".old");
    path.with_file_name(name)
}

fn updates_dir() -> anyhow::Result<PathBuf> {
    Ok(crate::data_dir()?.join("updates"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_is_the_default_status() {
        assert_eq!(Status::default(), Status::Disabled);
    }

    #[gpui::test]
    fn check_and_automatic_never_enable_updates(cx: &mut gpui::TestAppContext) {
        let store = Rc::new(Store::open_in_memory().unwrap());
        store.set_setting(SETTING, "on").unwrap();
        let updater = cx.new(|_| Updater {
            store: store.clone(),
            status: Status::Disabled,
        });
        updater.update(cx, |updater, cx| {
            assert!(updater.supported());
            assert!(!updater.automatic());
            updater.set_automatic(true, cx);
            assert!(!updater.automatic());
            assert_eq!(updater.status(), &Status::Disabled);
            updater.check(cx);
            assert_eq!(updater.status(), &Status::Disabled);
            updater.restart_to_update(cx);
            assert_eq!(updater.status(), &Status::Disabled);
        });
        assert_eq!(store.setting(SETTING).unwrap().as_deref(), Some("off"));
    }

    #[test]
    fn names_the_old_copy() {
        assert_eq!(
            old_path(Path::new("/Applications/Fern.app")),
            Path::new("/Applications/Fern.app.old")
        );
        assert_eq!(
            old_path(Path::new("dir/fern.exe")),
            Path::new("dir/fern.exe.old")
        );
    }
}
