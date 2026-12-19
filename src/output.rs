//! A picture without a monitor. Linux switches the graphics outputs off when no
//! monitor is connected, and the remote screen of AMT is black then. AMT can
//! not change that, only the running system can. So a short script runs there,
//! over SSH. By hand: https://tetronos.github.io/tetron-amttui/howto.html#screen

use std::process::Command;

/// What shall be done with the output of the machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// On, until the next restart.
    Now,
    /// On now, and after every restart.
    Always,
    /// As it was before.
    Undo,
}

impl Change {
    pub const ALL: [Change; 3] = [Change::Now, Change::Always, Change::Undo];

    pub fn label(self) -> &'static str {
        match self {
            Change::Now => "switch an output on until the next restart",
            Change::Always => "switch it on now and after every restart",
            Change::Undo => "undo both",
        }
    }
}

/// Is this a name that `ssh` may get? It must not look like an option, and
/// nothing in it may have a meaning for a shell.
pub fn good_target(t: &str) -> bool {
    !t.is_empty() && !t.starts_with('-') && t.chars().all(|c| c.is_ascii_alphanumeric() || "._-@:%".contains(c))
}

/// The script for the machine, for `sh` as root.
pub fn script(what: Change) -> String {
    script_in(what, "/sys/class/drm", "/etc/default/grub.d")
}

/// It holds no single quotes, because it is sent inside of them.
fn script_in(what: Change, drm: &str, grub: &str) -> String {
    // An output that is on without a monitor says "connected" too, but has no
    // data of a monitor (EDID).
    let find = format!(
        r#"set -e
file={grub}/remote-screen.cfg
free= ; forced= ; monitor=
for c in {drm}/card*-HDMI-* {drm}/card*-DVI-* {drm}/card*-DP-* {drm}/card*-eDP-*; do
  [ -e "$c/status" ] || continue
  if [ "$(cat "$c/status")" = connected ]; then
    if [ "$(wc -c < "$c/edid")" -gt 0 ]; then monitor=${{c##*/}}; else forced=$c; fi
  elif [ -z "$free" ]; then free=$c; fi
done
"#
    );
    let on = r#"if [ -n "$monitor" ]; then echo "There is a monitor at $monitor. Nothing was changed."; exit 3; fi
c=${forced:-$free}
if [ -z "$c" ]; then echo "No graphics output was found. Nothing was changed."; exit 4; fi
name=${c##*/}
if [ -z "$forced" ]; then echo on > "$c/status"; fi
echo "$name is on."
"#;
    let always = r#"option="video=${name#*-}:1024x768@60e"
if ! command -v update-grub > /dev/null; then
  echo "This system has no update-grub. Add this kernel option by hand: $option"; exit 5
fi
mkdir -p "${file%/*}"
echo "GRUB_CMDLINE_LINUX_DEFAULT=\"\$GRUB_CMDLINE_LINUX_DEFAULT $option\"" > "$file"
update-grub
echo "It will be on after every restart ($file)."
"#;
    let undo = r#"if [ -e "$file" ]; then rm "$file"; update-grub; echo "$file was removed."; fi
if [ -n "$forced" ]; then echo detect > "$forced/status"; echo "${forced##*/} is off without a monitor again."; fi
echo "Done."
"#;
    match what {
        Change::Now => find + on,
        Change::Always => find + on + always,
        Change::Undo => find + undo,
    }
}

/// `ssh` with the script. It needs the terminal, for the questions of `ssh`
/// and `sudo`. We never see those passwords.
pub fn command(target: &str, what: Change) -> Command {
    let sudo = if target.starts_with("root@") { "" } else { "sudo " };
    let mut c = Command::new("ssh");
    c.args(["-t", "--", target]).arg(format!("{sudo}sh -c '{}'", script(what)));
    c
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proc::{self, PrivateDir};
    use std::fs;
    use std::time::Duration;

    /// Run the script on a folder that looks like the one of Linux.
    /// `outputs`: name, status, data of a monitor.
    fn run(what: Change, outputs: &[(&str, &str, &str)], grub: bool) -> (PrivateDir, Option<i32>, String) {
        let dir = PrivateDir::new().unwrap();
        let at = |p: &str| dir.path().join(p);
        for (name, status, edid) in outputs {
            fs::create_dir_all(at("drm").join(name)).unwrap();
            fs::write(at("drm").join(name).join("status"), format!("{status}\n")).unwrap();
            fs::write(at("drm").join(name).join("edid"), edid).unwrap();
        }
        fs::create_dir(at("bin")).unwrap();
        if grub {
            // `update-grub` as a link to a program that does nothing.
            std::os::unix::fs::symlink("/bin/true", at("bin/update-grub")).unwrap();
        }
        for p in ["cat", "wc", "mkdir", "rm"] {
            std::os::unix::fs::symlink(format!("/bin/{p}"), at("bin").join(p)).unwrap();
        }
        if what == Change::Undo {
            fs::create_dir(at("grub.d")).unwrap();
            fs::write(at("grub.d/remote-screen.cfg"), "x").unwrap();
        }
        let s = script_in(what, at("drm").to_str().unwrap(), at("grub.d").to_str().unwrap());
        let o = proc::run(Command::new("/bin/sh").args(["-c", &s]).env("PATH", at("bin")), b"", Duration::from_secs(10)).unwrap();
        (dir, o.code, o.out + &o.err)
    }

    fn status(d: &PrivateDir, name: &str) -> String {
        fs::read_to_string(d.path().join("drm").join(name).join("status")).unwrap().trim().into()
    }

    const NONE: [(&str, &str, &str); 3] = [("card0-DP-1", "disconnected", ""), ("card0-HDMI-A-1", "disconnected", ""), ("card0-HDMI-A-2", "disconnected", "")];

    #[test]
    fn one_free_output_is_switched_on() {
        let (d, code, text) = run(Change::Now, &NONE, true);
        assert_eq!((code, text.as_str()), (Some(0), "card0-HDMI-A-1 is on.\n"));
        assert_eq!([status(&d, "card0-HDMI-A-1"), status(&d, "card0-HDMI-A-2"), status(&d, "card0-DP-1")], ["on", "disconnected", "disconnected"]);
        assert!(!d.path().join("grub.d").exists());
    }

    #[test]
    fn a_real_monitor_is_left_alone() {
        for what in [Change::Now, Change::Always] {
            let (d, code, text) = run(what, &[("card1-DP-2", "connected", "EDID"), ("card1-HDMI-A-1", "disconnected", "")], true);
            assert!(code == Some(3) && text.contains("monitor at card1-DP-2"), "{text}");
            assert!(status(&d, "card1-HDMI-A-1") == "disconnected" && !d.path().join("grub.d").exists());
        }
    }

    #[test]
    fn always_writes_the_kernel_option() {
        let file = |d: &PrivateDir| fs::read_to_string(d.path().join("grub.d/remote-screen.cfg"));
        let (d, code, text) = run(Change::Always, &NONE, true);
        assert_eq!(code, Some(0), "{text}");
        assert_eq!(file(&d).unwrap(), "GRUB_CMDLINE_LINUX_DEFAULT=\"$GRUB_CMDLINE_LINUX_DEFAULT video=HDMI-A-1:1024x768@60e\"\n");
        // One that is on already stays the one.
        let (d, ..) = run(Change::Always, &[("card0-HDMI-A-1", "disconnected", ""), ("card0-HDMI-A-2", "connected", "")], true);
        assert!(file(&d).unwrap().contains("video=HDMI-A-2:"));
        let (d, code, text) = run(Change::Always, &NONE, false);
        assert!(code == Some(5) && text.contains("by hand: video=HDMI-A-1:1024x768@60e") && file(&d).is_err(), "{text}");
    }

    #[test]
    fn undo_and_nothing_to_do() {
        let (d, code, text) = run(Change::Undo, &[("card0-HDMI-A-1", "connected", "")], true);
        assert!(code == Some(0) && status(&d, "card0-HDMI-A-1") == "detect" && !d.path().join("grub.d/remote-screen.cfg").exists(), "{text}");
        assert_eq!(run(Change::Now, &[], true).1, Some(4));
    }

    #[test]
    fn nothing_dangerous_reaches_ssh() {
        assert!(good_target("ops@192.0.2.10") && good_target("lab-nuc") && good_target("root@fe80::1%eth0"));
        for bad in ["", "-oProxyCommand=x", "a b", "a;b", "$(x)", "a'b", "a\nb"] {
            assert!(!good_target(bad), "{bad}");
        }
        assert!(Change::ALL.iter().all(|c| !script(*c).contains('\'')));
        let args = |t| command(t, Change::Now).get_args().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>();
        assert!(args("ops@h")[3].starts_with("sudo sh -c '") && args("root@h")[3].starts_with("sh -c '"));
    }
}
