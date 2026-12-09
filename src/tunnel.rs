use std::{ffi::OsString, net::IpAddr, path::PathBuf, process::Stdio};

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use tokio::process::Command;

#[derive(Args)]
pub(crate) struct Options {
    /// SSH destination in the form user@host or host.
    destination: String,
    #[arg(long, default_value_t = 7878, value_parser = clap::value_parser!(u16).range(1..))]
    local_port: u16,
    #[arg(long, default_value_t = 7878, value_parser = clap::value_parser!(u16).range(1..))]
    remote_port: u16,
    #[arg(long, default_value_t = 22, value_parser = clap::value_parser!(u16).range(1..))]
    ssh_port: u16,
    #[arg(long)]
    identity_file: Option<PathBuf>,
}

#[derive(Subcommand)]
pub(crate) enum Direction {
    /// Open a local loopback port pointing to the server on the remote host.
    Connect(Options),
    /// Make the local server available on a loopback port on an SSH relay.
    Publish(Options),
}

impl Direction {
    fn args(&self) -> Result<Vec<OsString>> {
        let (option, direction, port_binding) = match self {
            Self::Connect(options) => (
                options,
                "-L",
                format!(
                    "127.0.0.1:{}:127.0.0.1:{}",
                    options.local_port, options.remote_port
                ),
            ),
            Self::Publish(options) => (
                options,
                "-R",
                format!(
                    "127.0.0.1:{}:127.0.0.1:{}",
                    options.remote_port, options.local_port
                ),
            ),
        };
        ensure!(
            valid_destination(&option.destination),
            "Expected an SSH destination such as user@host"
        );
        let mut args: Vec<OsString> = [
            "-F",
            "none",
            "-N",
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "ExitOnForwardFailure=yes",
            "-o",
            "ForwardAgent=no",
            "-o",
            "ForwardX11=no",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=3",
            "-p",
        ]
        .into_iter()
        .map(Into::into)
        .collect();
        args.push(option.ssh_port.to_string().into());
        if let Some(identity) = &option.identity_file {
            args.extend([
                "-o".into(),
                "IdentitiesOnly=yes".into(),
                "-i".into(),
                identity.as_os_str().into(),
            ]);
        }
        args.extend([
            direction.into(),
            port_binding.into(),
            "--".into(),
            option.destination.clone().into(),
        ]);
        Ok(args)
    }
}

fn valid_destination(destination: &str) -> bool {
    let (user, host) = destination
        .rsplit_once('@')
        .map_or((None, destination), |(user, host)| (Some(user), host));
    if user.is_some_and(|value| {
        value.is_empty()
            || value.starts_with('-')
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
    }) {
        return false;
    }
    !host.is_empty()
        && !host.starts_with('-')
        && (host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .is_ok()
            || host
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte)))
}

pub(crate) async fn run(direction: Direction) -> Result<()> {
    let mut child = Command::new("ssh")
        .args(direction.args()?)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("Could not start OpenSSH")?;

    tokio::select! {
        status = child.wait() => {
            let status = status.context("Could not await the SSH tunnel")?;
            ensure!(status.success(), "SSH tunnel exited with {status}");
        }
        _ = crate::shutdown_signal() => {
            child.kill().await.context("Could not close the SSH tunnel")?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(destination: &str) -> Options {
        Options {
            destination: destination.into(),
            local_port: 7878,
            remote_port: 17878,
            ssh_port: 2222,
            identity_file: None,
        }
    }

    #[test]
    fn both_forwarding_directions_bind_only_to_loopback() {
        for (direction, expected_flag, expected_binding) in [
            (
                Direction::Connect(options("dev@example.test")),
                "-L",
                "127.0.0.1:7878:127.0.0.1:17878",
            ),
            (
                Direction::Publish(options("dev@example.test")),
                "-R",
                "127.0.0.1:17878:127.0.0.1:7878",
            ),
        ] {
            let args = direction.args().unwrap();
            assert_eq!(
                args[args.len() - 4..],
                [expected_flag, expected_binding, "--", "dev@example.test"]
            );
            assert!(
                args.iter()
                    .any(|value| value == "StrictHostKeyChecking=yes")
            );
            assert!(args.iter().any(|value| value == "ExitOnForwardFailure=yes"));
        }
    }

    #[test]
    fn accepts_literal_ipv6_and_rejects_destination_options() {
        assert!(valid_destination("user@[::1]"));
        assert!(valid_destination("user@example.test"));
        for destination in [
            "-oProxyCommand=sh",
            "user@-host",
            "user@host:22",
            "user@host extra",
            "user;cmd@host",
        ] {
            assert!(Direction::Connect(options(destination)).args().is_err());
        }
    }
}
