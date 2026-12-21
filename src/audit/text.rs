use super::{Audit, FileFinding, Problem};
use crate::report::range_text;
use std::io::{self, Write};

pub(super) fn write(report: &Audit, mut output: impl Write) -> io::Result<()> {
    write_notices(report, &mut output)?;
    if report.shows.is_empty() {
        return writeln!(output, "No audit findings in the catalog.");
    }
    for show in &report.shows {
        writeln!(output, "{}", show.show)?;
        write_details(show, &mut output)?;
    }
    Ok(())
}

pub(super) fn write_notices(report: &Audit, mut output: impl Write) -> io::Result<()> {
    for (disk, notice) in &report.disks {
        if let Some(skipped) = notice.skipped {
            writeln!(output, "{disk} [{skipped}] (catalog metadata only)")?;
        }
        if !notice.cataloged {
            writeln!(output, "{disk} [no catalog scan]")?;
        }
        if notice.headers_unavailable != 0 {
            writeln!(
                output,
                "{disk} [{} MKV/MP4 headers unavailable in catalog]",
                notice.headers_unavailable,
            )?;
        }
    }
    Ok(())
}

pub(super) fn write_details(show: &super::Show, mut output: impl Write) -> io::Result<()> {
    if let Some(storage) = &show.storage {
        let split = if storage.split {
            " [spans multiple disks]"
        } else {
            ""
        };
        writeln!(output, "  Storage {} bytes{split}", storage.bytes)?;
        for (disk, size) in &storage.disks {
            writeln!(output, "    {disk}  {size} bytes")?;
        }
    }
    for gap in &show.missing {
        writeln!(
            output,
            "  S{:02} missing {}",
            gap.season,
            range_text(&gap.ranges)
        )?;
    }
    if !show.specials.is_empty() {
        writeln!(output, "  Specials")?;
        for special in &show.specials {
            write!(output, "    S{:02} {}  ", special.season, special.kind)?;
            write_file(&special.file, &mut output)?;
        }
    }
    for episode in &show.episodes {
        write!(output, "  S{:02}E{}", episode.season, episode.episode)?;
        if episode.duplicate {
            write!(output, " [duplicate]")?;
            if !episode.files.iter().any(|file| file.preferred) {
                write!(output, " [no usable copy found]")?;
            }
        }
        if episode.upgrade_candidates {
            write!(output, " [upgrade candidates]")?;
        }
        writeln!(output)?;
        for file in &episode.files {
            write!(output, "    ")?;
            write_file(file, &mut output)?;
        }
    }
    for file in &show.other_files {
        write!(output, "  ")?;
        write_file(file, &mut output)?;
    }
    Ok(())
}

fn write_file(file: &FileFinding, mut output: impl Write) -> io::Result<()> {
    write!(output, "{}  {} bytes  {}", file.disk, file.size, file.path)?;
    if let Some(resolution) = file.resolution {
        write!(output, "  {resolution}p")?;
    }
    if let Some(source) = file.source {
        write!(output, "  {source}")?;
    }
    if let Some(group) = &file.group {
        write!(output, "  [{group}]")?;
    }
    if let Some(version) = file.version {
        write!(output, "  v{version}")?;
    }
    if file.preferred {
        write!(output, " [preferred by duplicate ranking]")?;
    }
    if file.upgrade_candidate {
        write!(output, " [upgrade candidate]")?;
    }
    for problem in &file.problems {
        match problem {
            Problem::ZeroByte => write!(output, " [zero-byte file]")?,
            Problem::Incomplete => write!(output, " [incomplete download]")?,
            Problem::ContainerMismatch { expected, detected } => write!(
                output,
                " [container mismatch, expected {}, detected {}]",
                expected.label(),
                detected.label()
            )?,
            Problem::NoHeader { reason } => write!(output, " [no header: {reason}]")?,
            Problem::ZeroDuration => write!(output, " [header duration zero]")?,
            Problem::ShortDuration { duration_ms } => {
                write!(output, " [header duration {duration_ms} ms is too short]")?
            }
        }
    }
    writeln!(output)
}
