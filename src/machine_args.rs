use anyhow::{anyhow, bail, Context, Result};

const DEFAULT_MEMORY_MIB: u64 = 2048;

const MACHINE_USAGE: &str = "Manage the Linux VM on macOS

Usage: fast-docker machine COMMAND

Commands:
  status    Check if the machine is running
  start     Start the VM [--cpus N] [--memory MiB]
  stop      Shut down and keep the data disk
  rm        Delete the machine and its data disk

Run 'fast-docker machine COMMAND --help' for details.";

#[derive(Debug)]
pub enum MachineCommand {
    Help(&'static str),
    Start { cpus: usize, memory: u64 },
    Stop,
    Status,
    Remove { force: bool },
}

pub fn parse_machine(args: &[String]) -> Result<MachineCommand> {
    use MachineCommand::*;
    let Some((command, flags)) = args.split_first() else {
        return Ok(Help(MACHINE_USAGE));
    };
    let usage = match command.as_str() {
        "-h" | "--help" => return Ok(Help(MACHINE_USAGE)),
        "start" => "Start the Linux VM on macOS

Usage: fast-docker machine start [OPTIONS]

Options:
  --cpus N      CPU count (default: up to 4)
  --memory MiB  Memory in MiB (default: 2048)

Stop the machine before changing these settings.
Example:
  fast-docker machine start --cpus 2 --memory 4096",
        "stop" => "Shut down the VM and keep its data disk

Usage: fast-docker machine stop",
        "status" => "Print running or stopped without starting the VM

Usage: fast-docker machine status",
        "rm" => "Delete the stopped VM and its data disk
All VM images, containers and volumes will be lost.

Usage: fast-docker machine rm [OPTIONS]

Options:
  -f, --force  Skip the confirmation prompt",
        _ => bail!("Unknown machine command.\n\n{MACHINE_USAGE}"),
    };
    if flags.iter().any(|arg| matches!(arg.as_str(), "-h" | "--help")) {
        return Ok(Help(usage));
    }
    match command.as_str() {
        "start" => {
            let (cpus, memory) = start_flags(flags)
                .map_err(|e| anyhow!("{e}\n\nRun 'fast-docker machine start --help' for examples."))?;
            Ok(Start { cpus, memory })
        }
        "stop" if flags.is_empty() => Ok(Stop),
        "status" if flags.is_empty() => Ok(Status),
        "rm" if flags.iter().all(|arg| matches!(arg.as_str(), "-f" | "--force")) => {
            Ok(Remove { force: !flags.is_empty() })
        }
        _ => bail!("Unexpected argument.\n\n{usage}"),
    }
}

pub fn start_flags(args: &[String]) -> Result<(usize, u64)> {
    let ncpu = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
    let (mut cpus, mut memory) = (ncpu.min(4), DEFAULT_MEMORY_MIB);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let (flag, inline) = match a.split_once('=') {
            Some((f, v)) => (f, Some(v.to_string())),
            None => (a.as_str(), None),
        };
        let mut value = || inline.clone().or_else(|| it.next().cloned()).ok_or_else(|| anyhow!("flag needs an argument: {}", flag));
        match flag {
            "--cpus" => {
                cpus = value()?.parse().ok().filter(|&n| n > 0)
                    .context("--cpus needs a positive integer, e.g. --cpus 2")?;
            }
            "--memory" => {
                memory = value()?.parse().ok().filter(|&n| n > 0 && n <= u64::MAX >> 20)
                    .context("--memory needs a positive MiB count, e.g. --memory 2048")?;
            }
            _ => bail!("unknown flag: {}", flag),
        }
    }
    Ok((cpus, memory))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_flags_parse_both_forms() {
        assert_eq!(start_flags(&["--cpus".into(), "3".into(), "--memory=4096".into()]).unwrap(), (3, 4096));
        assert!(start_flags(&["--bogus".into()]).is_err());
    }

    #[test]
    fn machine_help_precedes_actions() {
        for command in ["start", "stop", "status", "rm"] {
            for flag in ["--help", "-h"] {
                let parsed = parse_machine(&[command.into(), flag.into()]).unwrap();
                assert!(matches!(parsed, MachineCommand::Help(usage) if usage.contains(&format!("machine {command}"))));
            }
        }
        for flags in [["-f", "--help"], ["-h", "--force"]] {
            let parsed = parse_machine(&["rm".into(), flags[0].into(), flags[1].into()]).unwrap();
            assert!(matches!(parsed, MachineCommand::Help(_)));
        }
    }

    #[test]
    fn machine_rejects_invalid_arguments_before_dispatch() {
        for args in ["stop extra", "status -f", "rm --force other", "start --cpus=0",
                     "start --memory", "start --memory 2G", "start --memory=17592186044416"] {
            assert!(parse_machine(&args.split_whitespace().map(String::from).collect::<Vec<_>>()).is_err(), "{args}");
        }
        assert!(matches!(parse_machine(&["rm".into()]), Ok(MachineCommand::Remove { force: false })));
        assert!(matches!(parse_machine(&["rm".into(), "--force".into()]), Ok(MachineCommand::Remove { force: true })));
    }
}

#[cfg(test)]
#[path = "bug_pbt/machine_args_g9.rs"]
mod bug_pbt_g9;
