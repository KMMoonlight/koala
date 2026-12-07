//! Foreground shell ownership: dropping a tool future also kills its shell group.
use std::io;
use tokio::process::Command;

pub type ManagedChild = Box<dyn process_wrap::tokio::ChildWrapper>;

pub struct ProcessGroup {
    #[cfg(unix)]
    id: Option<u32>,
}

impl ProcessGroup {
    /// The owning command has completed normally and its pipes have closed.
    pub fn completed(&mut self) {
        #[cfg(unix)]
        {
            self.id = None;
        }
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(id) = self.id.take() {
            let terminate = || {
                let group = -(id as i32);
                // SAFETY: spawn placed this child in a new process group.
                if unsafe { libc::kill(group, libc::SIGTERM) } != 0 {
                    return;
                }
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
                while std::time::Instant::now() < deadline {
                    if unsafe { libc::kill(group, 0) } != 0 {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                unsafe {
                    libc::kill(group, libc::SIGKILL);
                }
            };
            if tokio::runtime::Handle::try_current()
                .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
            {
                tokio::task::block_in_place(terminate);
            } else {
                terminate();
            }
        }
    }
}

pub fn spawn(command: Command) -> io::Result<(ManagedChild, ProcessGroup)> {
    #[cfg(windows)]
    {
        use process_wrap::tokio::{CommandWrap, JobObject, KillOnDrop};
        // Assign the suspended child before it can start descendants.
        let mut command = CommandWrap::from(command);
        let child = command.wrap(JobObject).wrap(KillOnDrop).spawn()?;
        Ok((child, ProcessGroup {}))
    }
    #[cfg(not(windows))]
    {
        let mut command = command;
        command.kill_on_drop(!cfg!(unix));
        #[cfg(unix)]
        command.process_group(0);
        let child = command.spawn()?;
        let group = ProcessGroup {
            #[cfg(unix)]
            id: child.id(),
        };
        Ok((Box::new(child), group))
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, BufReader};

    #[tokio::test]
    async fn cancelling_a_job_reaps_descendants() {
        let mut command = Command::new("powershell.exe");
        command.args(["-NoProfile", "-NonInteractive", "-Command",
            "$child = Start-Process -FilePath ping.exe -ArgumentList '-n','60','127.0.0.1' -WindowStyle Hidden -PassThru; Write-Output $child.Id; Wait-Process -Id $child.Id"])
            .stdout(std::process::Stdio::piped());
        let (mut child, group) = spawn(command).unwrap();
        let mut line = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(15),
            BufReader::new(child.stdout().take().unwrap()).read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        let pid: u32 = line.trim().parse().unwrap();
        drop(child);
        drop(group);

        let check =
            format!("if (Get-Process -Id {pid} -ErrorAction SilentlyContinue) {{exit 1}}; exit 0");
        let gone = async {
            loop {
                if Command::new("powershell.exe")
                    .args(["-NoProfile", "-Command", &check])
                    .status()
                    .await
                    .unwrap()
                    .success()
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), gone)
            .await
            .unwrap();
    }
}
