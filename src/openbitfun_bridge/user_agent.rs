//! Signed-in-user companion of a Windows host that runs as LocalSystem.
//!
//! OpenBitFun's service starts `--host` as SYSTEM so capture and input also reach
//! administrator windows, UAC prompts and the lock screen. Files, the clipboard
//! and terminals must still act as the signed-in user. As in an installed
//! RustDesk, that work belongs to a separate process running with the user's own
//! token: this companion is RustDesk's connection manager without a window, and
//! speaks its unmodified `_cm` protocol.
//!
//! Nobody is signed in on a sign-in screen. The host then serves picture and input
//! only, and the companion starts once somebody has signed in.
//!
//! The companion lives in a kill-on-close job owned by the host. It can never
//! outlive the session, even when the host crashes.

use hbb_common::anyhow::{anyhow, Result};

pub const AGENT_FLAG: &str = "--user-agent";
const VIEW_ONLY_FLAG: &str = "--view-only";
const HOST_APP_PREFIX: &str = "openbitfun-rd-host-";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentArgs {
    /// Isolated app name of the host. It also names the private `_cm` pipe.
    pub app_name: String,
    pub view_only: bool,
}

impl AgentArgs {
    /// The name becomes part of a pipe path and of a command line.
    fn new(app_name: &str, view_only: bool) -> Result<Self> {
        let valid = app_name.len() <= 96
            && app_name
                .strip_prefix(HOST_APP_PREFIX)
                .is_some_and(|rest| {
                    !rest.is_empty()
                        && rest
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                });
        if !valid {
            return Err(anyhow!("invalid user agent session"));
        }
        Ok(Self {
            app_name: app_name.to_owned(),
            view_only,
        })
    }

    pub(crate) fn parse(args: &[String]) -> Result<Self> {
        let name = args
            .iter()
            .position(|arg| arg == AGENT_FLAG)
            .and_then(|index| args.get(index + 1))
            .ok_or_else(|| anyhow!("missing user agent session"))?;
        Self::new(name, args.iter().any(|arg| arg == VIEW_ONLY_FLAG))
    }

    #[cfg(any(windows, test))]
    fn to_args(&self) -> Vec<&str> {
        let mut args = vec![AGENT_FLAG, self.app_name.as_str()];
        if self.view_only {
            args.push(VIEW_ONLY_FLAG);
        }
        args
    }
}

#[cfg(not(windows))]
pub(crate) fn run(args: &[String]) -> Result<()> {
    AgentArgs::parse(args)?;
    Err(anyhow!("the user agent is only used on Windows"))
}

#[cfg(windows)]
pub(crate) use windows_impl::{activate, ensure_running, is_active, run};

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use crate::ui_cm_interface::{start_ipc, Client, ConnectionManager, InvokeUiCM};
    use hbb_common::log;
    use std::sync::{Mutex, OnceLock};
    use windows::{
        core::PCWSTR,
        Win32::{
            Foundation::{CloseHandle, HANDLE, WAIT_TIMEOUT},
            System::{
                JobObjects::{
                    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
                    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                },
                Threading::{TerminateProcess, WaitForSingleObject},
            },
        },
    };

    static ACTIVE: OnceLock<AgentArgs> = OnceLock::new();
    static RUNNING: Mutex<Option<Agent>> = Mutex::new(None);

    struct OwnedHandle(HANDLE);

    // Process and job handles are valid on every thread of this process.
    unsafe impl Send for OwnedHandle {}

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    struct Agent {
        process: OwnedHandle,
        /// Closing the last handle, including on a crash, ends the companion.
        _job: OwnedHandle,
    }

    impl Agent {
        fn is_running(&self) -> bool {
            unsafe { WaitForSingleObject(self.process.0, 0) == WAIT_TIMEOUT }
        }
    }

    /// `true` when files, clipboard and terminals must leave this SYSTEM process.
    pub(crate) fn is_active() -> bool {
        ACTIVE.get().is_some()
    }

    /// Selects the companion for a LocalSystem host and starts it. An ordinary
    /// user-level host is unaffected and keeps doing this work in-process.
    pub(crate) fn activate(view_only: bool) -> Result<()> {
        if !crate::platform::is_root() {
            return Ok(());
        }
        let app_name = hbb_common::config::APP_NAME
            .read()
            .map_err(|_| anyhow!("host session name unavailable"))?
            .clone();
        let args = AgentArgs::new(&app_name, view_only)?;
        ACTIVE
            .set(args)
            .map_err(|_| anyhow!("user agent already selected"))?;
        // `start_ipc` waits for the sign-in before it asks for the companion. Until
        // then nothing may do its work instead: this process is SYSTEM.
        if crate::platform::is_prelogin() {
            log::info!("Nobody is signed in; the companion process starts later");
            return Ok(());
        }
        ensure_running()
    }

    /// Starts the companion unless it is already alive.
    pub(crate) fn ensure_running() -> Result<()> {
        let args = ACTIVE
            .get()
            .ok_or_else(|| anyhow!("no user agent for this host"))?;
        let mut running = RUNNING
            .lock()
            .map_err(|_| anyhow!("user agent state unavailable"))?;
        if running.as_ref().is_some_and(Agent::is_running) {
            return Ok(());
        }
        *running = None;
        *running = Some(launch(args)?);
        log::info!("Started the signed-in user's companion process");
        Ok(())
    }

    fn launch(args: &AgentArgs) -> Result<Agent> {
        let job = unsafe { CreateJobObjectW(None, PCWSTR::null()) }.map(OwnedHandle)?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&limits).cast(),
                std::mem::size_of_val(&limits) as u32,
            )?;
        }
        let process = OwnedHandle(HANDLE(
            crate::platform::launch_self_as_session_user(args.to_args())? as _,
        ));
        if let Err(error) = unsafe { AssignProcessToJobObject(job.0, process.0) } {
            // An unowned companion could outlive this session.
            unsafe {
                let _ = TerminateProcess(process.0, 1);
            }
            return Err(error.into());
        }
        Ok(Agent { process, _job: job })
    }

    /// The controlled side has no RustDesk window. OpenBitFun shows who is
    /// connected and owns the consent, so UI callbacks have nothing to do.
    #[derive(Clone)]
    struct NoWindow;

    impl InvokeUiCM for NoWindow {
        fn add_connection(&self, _client: &Client) {}
        fn remove_connection(&self, _id: i32, _close: bool) {}
        fn new_message(&self, _id: i32, _text: String) {}
        fn change_theme(&self, _dark: String) {}
        fn change_language(&self) {}
        fn show_elevation(&self, _show: bool) {}
        fn update_voice_call_state(&self, _client: &Client) {}
        fn file_transfer_log(&self, _action: &str, _log: &str) {}
    }

    /// Entry point of the companion process.
    pub(crate) fn run(args: &[String]) -> Result<()> {
        let args = AgentArgs::parse(args)?;
        if crate::platform::is_root() {
            // Serving files from here as SYSTEM would defeat its only purpose.
            return Err(anyhow!("the user agent must not run as SYSTEM"));
        }
        *hbb_common::config::APP_NAME
            .write()
            .map_err(|_| anyhow!("host session name unavailable"))? = args.app_name;
        if args.view_only {
            // In memory only: the companion leaves no files in the user's profile.
            hbb_common::config::OVERWRITE_SETTINGS
                .write()
                .map_err(|_| anyhow!("session settings unavailable"))?
                .insert("enable-file-transfer".into(), "N".into());
        }
        start_ipc(ConnectionManager {
            ui_handler: NoWindow,
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn arguments_round_trip_with_and_without_view_only() {
        for view_only in [false, true] {
            let args = AgentArgs::new("openbitfun-rd-host-42-0123abcdef", view_only).unwrap();
            assert_eq!(AgentArgs::parse(&strings(&args.to_args())).unwrap(), args);
        }
    }

    #[test]
    fn names_that_could_redirect_the_pipe_or_command_line_are_rejected() {
        for name in [
            "",
            "openbitfun-rd-host-",
            "RustDesk",
            "openbitfun-rd-viewer-1-a",
            "openbitfun-rd-host-1\\..\\other",
            "openbitfun-rd-host-1 --host",
            "openbitfun-rd-host-1\"",
        ] {
            assert!(
                AgentArgs::parse(&strings(&[AGENT_FLAG, name])).is_err(),
                "accepted {name:?}"
            );
        }
        let long = format!("{HOST_APP_PREFIX}{}", "a".repeat(120));
        assert!(AgentArgs::parse(&strings(&[AGENT_FLAG, &long])).is_err());
        assert!(AgentArgs::parse(&strings(&[AGENT_FLAG])).is_err());
    }
}
