//! builder/Containerfile's image, which the source package and the binary
//! builds are made in: Debian's tools on any host with podman, this one or
//! another over ssh. A job's input goes in on the container's stdin and the
//! packages come out on its stdout, as tar.

use anyhow::{ensure, Context, Result};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

const IMAGE: &str = "package-ci-builder";

fn podman(host: Option<&str>, args: &[String]) -> Command {
    match host {
        None => {
            let mut cmd = Command::new("podman");
            cmd.args(args);
            cmd
        }
        Some(host) => {
            let mut cmd = Command::new("ssh");
            cmd.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=30",
                      "-o", "ServerAliveInterval=30", "-o", "ServerAliveCountMax=4", host, "podman"])
                .args(args.iter().map(|a| format!("'{}'", a.replace('\'', r"'\''"))));
            cmd
        }
    }
}

/// Runs the image's @entrypoint with @args, @input's output on its stdin, and
/// unpacks what it writes into @result
pub fn run(host: Option<&str>, podman_opts: &[&str], entrypoint: &str, args: &[String],
           input: &mut Command, result: &Path) -> Result<()> {
    let mut image = podman(host, &["build", "-q", "-t", IMAGE, "-"].map(String::from))
        .stdin(Stdio::piped()).spawn().context("building the builder image")?;
    image.stdin.take().unwrap().write_all(include_bytes!("../builder/Containerfile"))?;
    ensure!(image.wait()?.success(), "building the builder image failed");

    let mut run_args: Vec<String> = ["run", "--rm", "-i", "--network=host"].map(String::from).into();
    run_args.extend(podman_opts.iter().map(|o| o.to_string()));
    run_args.extend([format!("--entrypoint={entrypoint}"), IMAGE.into()]);
    run_args.extend_from_slice(args);

    let mut input = input.stdout(Stdio::piped()).spawn().context("running the input")?;
    let mut container = podman(host, &run_args);
    println!("+ {container:?}");
    let mut container = container.stdin(input.stdout.take().unwrap())
        .stdout(Stdio::piped()).spawn().context("running the container")?;
    let unpack = Command::new("tar").arg("-x").arg("-C").arg(result)
        .stdin(container.stdout.take().unwrap()).status().context("running tar")?;

    ensure!(container.wait()?.success(), "{entrypoint} failed");
    ensure!(input.wait()?.success() && unpack.success(), "copying in or out of the container failed");
    Ok(())
}
