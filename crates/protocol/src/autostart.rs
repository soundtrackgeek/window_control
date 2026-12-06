use crate::updater::hidden_command;
use anyhow::{Context, Result, bail};
use std::fs;
use std::path::{Path, PathBuf};

pub const HOST_TASK_NAME: &str = r"\WindowControlHost";
pub const CLIENT_TASK_NAME: &str = r"\WindowControlTray";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutostartSpec {
    pub task_name: String,
    pub description: String,
    pub exe_path: PathBuf,
    pub arguments: String,
    pub working_dir: PathBuf,
    pub run_elevated: bool,
}

pub fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn build_task_xml(spec: &AutostartSpec, user_id: &str) -> String {
    let user_xml = xml_escape(user_id);
    let desc_xml = xml_escape(&spec.description);
    let exe_xml = xml_escape(&spec.exe_path.to_string_lossy());
    let args_xml = xml_escape(&spec.arguments);
    let wd_xml = xml_escape(&spec.working_dir.to_string_lossy());
    let run_level = if spec.run_elevated {
        "HighestAvailable"
    } else {
        "LeastPrivilege"
    };

    let args_block = if args_xml.is_empty() {
        String::new()
    } else {
        format!("\n      <Arguments>{args_xml}</Arguments>")
    };

    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\r\n\
<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\r\n\
  <RegistrationInfo>\r\n\
    <Description>{desc_xml}</Description>\r\n\
  </RegistrationInfo>\r\n\
  <Triggers>\r\n\
    <LogonTrigger>\r\n\
      <Enabled>true</Enabled>\r\n\
      <UserId>{user_xml}</UserId>\r\n\
    </LogonTrigger>\r\n\
  </Triggers>\r\n\
  <Principals>\r\n\
    <Principal id=\"Author\">\r\n\
      <UserId>{user_xml}</UserId>\r\n\
      <LogonType>InteractiveToken</LogonType>\r\n\
      <RunLevel>{run_level}</RunLevel>\r\n\
    </Principal>\r\n\
  </Principals>\r\n\
  <Settings>\r\n\
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\r\n\
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\r\n\
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\r\n\
    <AllowHardTerminate>true</AllowHardTerminate>\r\n\
    <StartWhenAvailable>true</StartWhenAvailable>\r\n\
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>\r\n\
    <IdleSettings>\r\n\
      <StopOnIdleEnd>false</StopOnIdleEnd>\r\n\
      <RestartOnIdle>false</RestartOnIdle>\r\n\
    </IdleSettings>\r\n\
    <AllowStartOnDemand>true</AllowStartOnDemand>\r\n\
    <Enabled>true</Enabled>\r\n\
    <Hidden>false</Hidden>\r\n\
    <RunOnlyIfIdle>false</RunOnlyIfIdle>\r\n\
    <WakeToRun>false</WakeToRun>\r\n\
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>\r\n\
    <Priority>7</Priority>\r\n\
    <RestartOnFailure>\r\n\
      <Interval>PT1M</Interval>\r\n\
      <Count>3</Count>\r\n\
    </RestartOnFailure>\r\n\
  </Settings>\r\n\
  <Actions Context=\"Author\">\r\n\
    <Exec>\r\n\
      <Command>{exe_xml}</Command>{args_block}\r\n\
      <WorkingDirectory>{wd_xml}</WorkingDirectory>\r\n\
    </Exec>\r\n\
  </Actions>\r\n\
</Task>\r\n"
    )
}

pub fn encode_utf16le_bom(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + s.len() * 2);
    out.push(0xFF);
    out.push(0xFE);
    for unit in s.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

pub fn current_windows_user_id() -> Result<String> {
    if let Ok(username) = std::env::var("USERNAME")
        && !username.trim().is_empty()
    {
        if let Ok(domain) = std::env::var("USERDOMAIN")
            && !domain.trim().is_empty()
        {
            return Ok(format!("{domain}\\{username}"));
        }
        return Ok(username);
    }

    let output = hidden_command("whoami.exe")
        .output()
        .context("invoke whoami.exe")?;
    if output.status.success() {
        let user = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !user.is_empty() {
            return Ok(user);
        }
    }
    bail!("could not determine current Windows user identity")
}

/// Prefer the GUI-subsystem companion binary sitting alongside `current_exe`,
/// falling back to `current_exe` itself if the companion isn't present.
pub fn resolve_gui_sibling_exe(current_exe: &Path, gui_exe_name: &str) -> PathBuf {
    if let Some(dir) = current_exe.parent() {
        let sibling = dir.join(gui_exe_name);
        if sibling.is_file() {
            return sibling;
        }
    }
    current_exe.to_path_buf()
}

pub fn install_logon_task(spec: &AutostartSpec) -> Result<()> {
    let user_id = current_windows_user_id()?;
    let xml = build_task_xml(spec, &user_id);
    let encoded = encode_utf16le_bom(&xml);

    let tmp_name = format!(
        "wc_task_{}_{}.xml",
        spec.task_name.trim_start_matches('\\'),
        std::process::id()
    );
    let tmp_path = std::env::temp_dir().join(tmp_name);
    fs::write(&tmp_path, encoded)
        .with_context(|| format!("write temporary task XML {}", tmp_path.display()))?;

    let output = hidden_command("schtasks.exe")
        .args(["/Create", "/TN", &spec.task_name, "/XML"])
        .arg(&tmp_path)
        .arg("/F")
        .output()
        .context("run schtasks.exe /Create")?;
    let _ = fs::remove_file(&tmp_path);

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        bail!(
            "schtasks /Create /TN {} failed: {} {}",
            spec.task_name,
            stderr.trim(),
            stdout.trim()
        );
    }
    Ok(())
}

pub fn uninstall_logon_task(task_name: &str) -> Result<bool> {
    let output = hidden_command("schtasks.exe")
        .args(["/Delete", "/TN", task_name, "/F"])
        .output()
        .context("run schtasks.exe /Delete")?;
    if output.status.success() {
        return Ok(true);
    }
    let combined = format!(
        "{} {}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    )
    .to_ascii_lowercase();
    if combined.contains("cannot find the file specified") || combined.contains("does not exist") {
        return Ok(false);
    }
    bail!("schtasks /Delete /TN {task_name} failed: {}", combined.trim());
}

pub fn query_logon_task(task_name: &str) -> Result<Option<String>> {
    let output = hidden_command("schtasks.exe")
        .args(["/Query", "/TN", task_name, "/FO", "LIST", "/V"])
        .output()
        .context("run schtasks.exe /Query")?;
    if output.status.success() {
        return Ok(Some(String::from_utf8_lossy(&output.stdout).trim().to_string()));
    }
    let combined = format!(
        "{} {}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    )
    .to_ascii_lowercase();
    if combined.contains("cannot find the file specified") || combined.contains("does not exist") {
        return Ok(None);
    }
    bail!("schtasks /Query /TN {task_name} failed: {}", combined.trim());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_escape_handles_special_chars() {
        assert_eq!(
            xml_escape(r#"C:\Apps & More\<"foo">'bar'"#),
            r"C:\Apps &amp; More\&lt;&quot;foo&quot;&gt;&apos;bar&apos;"
        );
    }

    #[test]
    fn build_task_xml_uses_interactive_token_and_no_time_limit() {
        let spec = AutostartSpec {
            task_name: HOST_TASK_NAME.into(),
            description: "Window Control Host".into(),
            exe_path: PathBuf::from(r"C:\_code\window_control\target\release\window-control-hostw.exe"),
            arguments: r#"serve --config "C:\Users\Me & Co\host.toml""#.into(),
            working_dir: PathBuf::from(r"C:\_code\window_control\target\release"),
            run_elevated: false,
        };
        let xml = build_task_xml(&spec, r"JORNCOMPUTER\jtill");
        assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(xml.contains("<RunLevel>LeastPrivilege</RunLevel>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(xml.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>"));
        assert!(xml.contains("<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>"));
        assert!(xml.contains("<UserId>JORNCOMPUTER\\jtill</UserId>"));
        assert!(xml.contains("&amp;"));
        assert!(xml.contains("&quot;"));

        let elev = AutostartSpec {
            run_elevated: true,
            ..spec
        };
        assert!(build_task_xml(&elev, "user").contains("<RunLevel>HighestAvailable</RunLevel>"));
    }

    #[test]
    fn encode_utf16le_bom_produces_valid_bom_and_text() {
        let text = "<?xml version=\"1.0\"?>";
        let bytes = encode_utf16le_bom(text);
        assert_eq!(&bytes[0..2], &[0xFF, 0xFE]);
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(String::from_utf16(&units).expect("utf16"), text);
    }

    #[test]
    fn resolve_gui_sibling_prefers_existing_gui_exe() {
        let dir = std::env::temp_dir().join(format!("wc_gui_sib_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let cli_exe = dir.join("window-control.exe");
        let gui_exe = dir.join("window-controlw.exe");
        fs::write(&cli_exe, b"cli").expect("write cli");

        // Falls back when sibling is absent.
        assert_eq!(
            resolve_gui_sibling_exe(&cli_exe, "window-controlw.exe"),
            cli_exe
        );

        // Returns sibling when present.
        fs::write(&gui_exe, b"gui").expect("write gui");
        assert_eq!(
            resolve_gui_sibling_exe(&cli_exe, "window-controlw.exe"),
            gui_exe
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
