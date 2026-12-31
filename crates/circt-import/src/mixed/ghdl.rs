//! The optional GHDL executable remains isolated. Commands are argv arrays.
//! Quoting is for provenance only and is never sent to a shell.
use super::*;
use std::process::Command;

#[derive(Debug, Deserialize)]
pub struct Ghdl {
    pub workdir: PathBuf,
    pub work: Option<String>,
    pub std: Option<String>,
    pub tool: Option<String>,
    #[serde(default)]
    pub extra_args: Vec<String>,
}

impl Ghdl {
    pub fn library(&self) -> &str {
        self.work
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("work")
    }

    pub fn for_config(config: &Config, library: Option<String>, extra_args: Vec<String>) -> Self {
        Self {
            workdir: config.vhdl_workdir.clone(),
            work: library,
            std: Some(config.vhdl_standard.clone()),
            tool: None,
            extra_args,
        }
    }

    pub fn analyze(&self, path: &Path) -> Result<ToolOutput> {
        self.run(path, None)
    }
    pub fn synthesize(&self, entity: &str, path: &Path) -> Result<ToolOutput> {
        self.run(path, Some(entity))
    }

    fn run(&self, out_path: &Path, entity: Option<&str>) -> Result<ToolOutput> {
        let tool = self.tool.as_deref().unwrap_or("ghdl");
        let mut args = vec![
            if entity.is_some() {
                "--synth".into()
            } else {
                "-a".into()
            },
            format!("--std={}", self.std.as_deref().unwrap_or("08")),
            format!("--workdir={}", self.workdir.display()),
            format!("--work={}", self.library()),
            format!("-P{}", self.workdir.display()),
        ];
        args.extend(self.extra_args.iter().cloned());
        if let Some(name) = entity {
            args.extend(["--out=verilog".into(), name.into()]);
        } else {
            args.push(out_path.to_string_lossy().into_owned());
        }
        let command = std::iter::once(tool)
            .chain(args.iter().map(String::as_str))
            .map(escape)
            .collect::<Vec<_>>()
            .join(" ");
        let result = Command::new(tool).args(args).output();
        let (success, stdout, stderr) = match result {
            Ok(out) => {
                if entity.is_some() && out.status.success() {
                    fs::write(out_path, &out.stdout)
                        .map_err(|e| format!("{}: {e}", out_path.display()))?;
                }
                (
                    out.status.success(),
                    String::from_utf8_lossy(&out.stdout).into_owned(),
                    String::from_utf8_lossy(&out.stderr).into_owned(),
                )
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                (false, String::new(), format!("Tool not found: {tool}"))
            }
            Err(e) => return Err(format!("Cannot run {tool}: {e}")),
        };
        Ok(ToolOutput {
            success,
            command,
            stdout,
            stderr,
            output_path: out_path.into(),
            tool: tool.into(),
        })
    }
}

// Manifest order need not be dependency order. Retry only failed units and
// report the first failure as soon as a pass makes no progress.
pub fn analyze(config: &Config) -> Result<Vec<String>> {
    let mut commands = vec![];
    let mut pending: Vec<_> = config.vhdl_files.iter().collect();
    while !pending.is_empty() {
        let count = pending.len();
        let mut failed = vec![];
        let mut first_error = None;
        for file in pending {
            let invocation = Ghdl::for_config(
                config,
                file.library.clone(),
                config.vhdl_analyze_args.clone(),
            );
            let result = invocation.analyze(&file.path)?;
            if !result.success {
                first_error.get_or_insert_with(|| {
                    format!(
                        "VHDL analysis failed.\nCommand: {}\n{}",
                        result.command, result.stderr
                    )
                });
                failed.push(file);
            }
            commands.push(result.command);
        }
        if failed.len() == count {
            return Err(first_error.ok_or("VHDL analysis failed")?);
        }
        pending = failed;
    }
    Ok(commands)
}
