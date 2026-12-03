//! Detailed hardware / OS / software / user inventory (R7), shared by worker and server.

use serde::{Deserialize, Serialize};

pub const MAX_SOFTWARE: usize = 5000;
pub const MAX_DEVICES: usize = 64;
pub const MAX_USERS: usize = 256;
pub const MAX_FIELD_CHARS: usize = 256;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiskInfo {
    pub name: String,
    pub size_bytes: u64,
    pub model: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NicInfo {
    pub name: String,
    pub mac: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HardwareInfo {
    pub cpu: String,
    pub cores: u32,
    pub ram_bytes: u64,
    pub disks: Vec<DiskInfo>,
    pub nics: Vec<NicInfo>,
    pub serial: String,
    pub model: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OsInfo {
    pub name: String,
    pub version: String,
    pub kernel: String,
    pub uptime_secs: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SoftwareItem {
    pub name: String,
    pub version: String,
    pub source: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UserInfo {
    pub logged_in: Vec<String>,
    pub admins: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DetailedInventory {
    pub hw: HardwareInfo,
    pub os: OsInfo,
    pub software: Vec<SoftwareItem>,
    pub users: UserInfo,
    pub collected_at_unix: u64,
    pub sha256: String,
}

fn clamp(s: &mut String) {
    if s.chars().count() > MAX_FIELD_CHARS {
        *s = s.chars().take(MAX_FIELD_CHARS).collect();
    }
    if s.chars().any(char::is_control) {
        *s = s.chars().filter(|c| !c.is_control()).collect();
    }
}

impl DetailedInventory {
    /// Content hash that ignores volatile fields (collection time, uptime, the hash itself).
    pub fn content_hash(&self) -> String {
        let mut stable = self.clone();
        stable.collected_at_unix = 0;
        stable.os.uptime_secs = 0;
        stable.sha256 = String::new();
        let bytes = serde_json::to_vec(&stable).unwrap_or_default();
        let digest = ring::digest::digest(&ring::digest::SHA256, &bytes);
        crate::fleet::proto::digest_hex(&digest)
    }

    /// Bounds every list and string; the server applies this to worker-reported data.
    pub fn sanitize(&mut self) {
        self.software.truncate(MAX_SOFTWARE);
        self.hw.disks.truncate(MAX_DEVICES);
        self.hw.nics.truncate(MAX_DEVICES);
        self.users.logged_in.truncate(MAX_USERS);
        self.users.admins.truncate(MAX_USERS);
        for s in [
            &mut self.hw.cpu,
            &mut self.hw.serial,
            &mut self.hw.model,
            &mut self.os.name,
            &mut self.os.version,
            &mut self.os.kernel,
        ] {
            clamp(s);
        }
        for d in &mut self.hw.disks {
            clamp(&mut d.name);
            clamp(&mut d.model);
        }
        for n in &mut self.hw.nics {
            clamp(&mut n.name);
            clamp(&mut n.mac);
        }
        for p in &mut self.software {
            clamp(&mut p.name);
            clamp(&mut p.version);
            clamp(&mut p.source);
        }
        for u in self
            .users
            .logged_in
            .iter_mut()
            .chain(&mut self.users.admins)
        {
            clamp(u);
        }
        self.sha256 = self.content_hash();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_ignores_volatile_fields_and_sanitize_bounds() {
        let mut a = DetailedInventory::default();
        a.os.name = "Linux".into();
        let h = a.content_hash();
        a.collected_at_unix = 99;
        a.os.uptime_secs = 12;
        assert_eq!(a.content_hash(), h);
        a.os.version = "2".into();
        assert_ne!(a.content_hash(), h);

        a.hw.cpu = "x\n".repeat(1000);
        a.software = vec![SoftwareItem::default(); MAX_SOFTWARE + 5];
        a.sanitize();
        assert!(a.hw.cpu.chars().count() <= MAX_FIELD_CHARS);
        assert!(!a.hw.cpu.contains('\n'));
        assert_eq!(a.software.len(), MAX_SOFTWARE);
        assert_eq!(a.sha256, a.content_hash());
    }
}
