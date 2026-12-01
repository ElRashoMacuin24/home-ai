use serde::Serialize;
use std::{io, process::Command};

#[derive(Debug, Serialize)]
pub struct GpuAdapter {
    pub name: String,
    pub total_mib: u64,
    pub free_mib: u64,
    pub driver_version: String,
}

pub fn probe_gpus() -> io::Result<Vec<GpuAdapter>> {
    let output = Command::new("nvidia-smi")
        .args([
            "--query-gpu=name,memory.total,memory.free,driver_version",
            "--format=csv,noheader,nounits",
        ])
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(io::Error::other(format!(
            "nvidia-smi failed ({}): {} {}",
            output.status,
            stderr.trim(),
            stdout.trim()
        )));
    }

    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(parse_adapter)
        .collect()
}

fn parse_adapter(line: &str) -> io::Result<GpuAdapter> {
    let fields: Vec<_> = line.rsplitn(4, ',').map(str::trim).collect();
    let [driver, free, total, name] = fields.as_slice() else {
        return Err(io::Error::other("unexpected nvidia-smi CSV output"));
    };
    Ok(GpuAdapter {
        name: (*name).to_owned(),
        total_mib: total.parse().map_err(io::Error::other)?,
        free_mib: free.parse().map_err(io::Error::other)?,
        driver_version: (*driver).to_owned(),
    })
}
