use std::{
    env, fs,
    fs::{File, OpenOptions},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::network::endpoint;

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct Device {
    pub name: String,
    pub address: String,
}

pub fn settings_dir() -> Result<PathBuf> {
    env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join(".config"))
        })
        .map(|dir| dir.join("microphone-share"))
        .context("Set HOME or XDG_CONFIG_HOME to save connections")
}

pub fn load(dir: &Path) -> Result<Vec<Device>> {
    let path = dir.join("connections.json");
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut devices: Vec<Device> =
        serde_json::from_reader(file).with_context(|| format!("Reading {}", path.display()))?;
    for device in &mut devices {
        device.address = endpoint(&device.address).context("Invalid saved device address")?;
    }
    Ok(devices)
}

// Reload under the lock so two instances on different listening ports can share this file.
pub fn change(dir: &Path, address: &str, name: Option<&str>) -> Result<Vec<Device>> {
    let address = endpoint(address)?;
    fs::create_dir_all(dir)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(dir.join("connections.lock"))?;
    lock.lock()?;
    let mut devices = load(dir)?;
    devices.retain(|d| d.address != address);
    if let Some(name) = name {
        devices.insert(
            0,
            Device {
                name: name.to_owned(),
                address,
            },
        );
    }
    let mut staged = NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(&mut staged, &devices)?;
    staged.write_all(b"\n")?;
    staged.as_file().sync_all()?;
    staged.persist(dir.join("connections.json"))?;
    Ok(devices)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reconnect_addresses_survive_restart_and_forgetting() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        change(dir, "host.example:51000", Some("Studio")).unwrap();
        change(dir, "[::1]:51001", Some("Laptop")).unwrap();
        change(dir, "host.example:51000", Some("Renamed")).unwrap();
        assert_eq!(load(dir).unwrap().len(), 2);
        change(dir, "[::1]:51001", None).unwrap();
        assert_eq!(
            load(dir).unwrap(),
            [Device {
                name: "Renamed".into(),
                address: "host.example:51000".into()
            }]
        );
        fs::write(dir.join("connections.json"), "damaged").unwrap();
        assert!(change(dir, "other:51000", Some("Other")).is_err());
        assert_eq!(
            fs::read_to_string(dir.join("connections.json")).unwrap(),
            "damaged"
        );
    }
}
