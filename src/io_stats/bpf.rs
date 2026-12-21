use super::{Bytes, Counters, HEAT_INTERVAL};
use anyhow::{Context, Result, ensure};
use std::ffi::OsStr;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Instant;

const SCRIPT: &str = include_str!("../../contrib/bpftrace/disk-io.bt");

#[derive(Default)]
pub(super) struct Parser {
    counters: Counters,
    previous: Counters,
}

impl Parser {
    pub fn line(&mut self, text: &str) -> Option<Counters> {
        let text = text.trim();
        if text == "hddctl tick" {
            let current = std::mem::take(&mut self.counters);
            let delta = current
                .iter()
                .filter_map(|(device, total)| {
                    Some((
                        device.clone(),
                        total.delta(self.previous.get(device).copied().unwrap_or_default())?,
                    ))
                })
                .collect();
            self.previous = current;
            return Some(delta);
        }
        let (map, line) = text.split_once('[')?;
        let (device, value) = line.split_once("]:")?;
        let (major, minor) = device.split_once(',')?;
        let major = major.trim().parse::<u32>().ok()?;
        let minor = minor.trim().parse::<u32>().ok()?;
        let value = value.trim().parse::<u64>().ok()?;
        let bytes = match map {
            "@read" => Bytes {
                read: value,
                written: 0,
            },
            "@write" => Bytes {
                read: 0,
                written: value,
            },
            _ => return None,
        };
        self.counters
            .entry(format!("{major}:{minor}"))
            .or_default()
            .add(bytes);
        None
    }
}

pub(super) struct Stream {
    child: Child,
    receiver: Receiver<Counters>,
    last_tick: Instant,
    ready: bool,
}

impl Stream {
    pub fn start() -> Result<Self> {
        Self::launch(OsStr::new("bpftrace"))
    }

    pub(super) fn launch(program: &OsStr) -> Result<Self> {
        let mut child = Command::new(program)
            .args(["-q", "-B", "none", "-e", SCRIPT])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("start bpftrace")?;
        let output = child.stdout.take().context("open bpftrace stdout")?;
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut parser = Parser::default();
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                if let Some(frame) = parser.line(&line)
                    && sender.send(frame).is_err()
                {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            receiver,
            last_tick: Instant::now(),
            ready: false,
        })
    }

    #[cfg(test)]
    pub(super) fn wait_for_exit(&mut self) -> Result<()> {
        self.child.wait()?;
        Ok(())
    }

    pub fn drain(&mut self) -> Result<Option<Vec<Counters>>> {
        let mut frames = Vec::new();
        loop {
            match self.receiver.try_recv() {
                Ok(frame) => frames.push(frame),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => anyhow::bail!("bpftrace stream closed"),
            }
        }
        ensure!(self.child.try_wait()?.is_none(), "bpftrace exited");
        if !frames.is_empty() {
            self.last_tick = Instant::now();
            self.ready = true;
        }
        ensure!(
            self.last_tick.elapsed() < HEAT_INTERVAL * 5,
            "bpftrace stopped emitting ticks"
        );
        Ok(self.ready.then_some(frames))
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
