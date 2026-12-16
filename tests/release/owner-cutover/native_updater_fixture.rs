#![windows_subsystem = "windows"]
// Disposable CI fixture only. Never use as a real agent.
use std::{env, fs, path::PathBuf, process::{Command, Stdio}, thread, time::Duration};
#[cfg(windows)] use std::os::windows::process::CommandExt;
fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() != 3 || args[1] != "--arguments-file" { return; }
    let config = PathBuf::from(&args[2]);
    let root = match config.parent() { Some(x) => x, None => return };
    if !root.join("DISPOSABLE_CI_FIXTURE").is_file() { return; }
    #[cfg(candidate)] let variant = "candidate";
    #[cfg(not(candidate))] let variant = "baseline";
    let _ = fs::write(root.join(format!("fixture-{variant}-{}.txt",std::process::id())),variant);
    loop {
        #[cfg(candidate)] {
            let trigger = root.join("probe-request.txt");
            if let Ok(text) = fs::read_to_string(&trigger) {
                let lines: Vec<&str> = text.lines().collect();
                if lines.len() == 3 && fs::rename(&trigger,root.join("probe-consumed.txt")).is_ok() {
                    let result = Command::new(lines[0]).args(["-I","-B",lines[1],lines[2]])
                        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
                        .creation_flags(0x0000_0008).status();
                    let _ = fs::write(root.join("probe-exit.txt"),format!("{:?}",result));
                }
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
}
