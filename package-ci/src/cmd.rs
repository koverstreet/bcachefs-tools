use anyhow::{ensure, Context, Result};
use std::process::{Command, Stdio};

pub fn run(cmd: &mut Command) -> Result<()> {
    println!("+ {cmd:?}");
    let status = cmd.status().with_context(|| format!("running {cmd:?}"))?;
    ensure!(status.success(), "{cmd:?}: {status}");
    Ok(())
}

pub fn output(cmd: &mut Command) -> Result<String> {
    let out = cmd.stderr(Stdio::inherit()).output()
        .with_context(|| format!("running {cmd:?}"))?;
    ensure!(out.status.success(), "{cmd:?}: {}", out.status);
    Ok(String::from_utf8(out.stdout)
        .with_context(|| format!("{cmd:?}: output is not UTF-8"))?
        .trim()
        .to_string())
}
