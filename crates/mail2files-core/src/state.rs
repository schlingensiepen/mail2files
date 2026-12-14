//! Small persistent state: when each target was first configured.

use std::{collections::BTreeMap, fs, io, path::Path};

use jiff::Timestamp;

use crate::fsutil::write_atomic;

/// Loads `targets.json` from `state_dir`, adds `now` for every name not yet
/// known, saves the file and returns the first-seen time of each name.
pub fn first_seen(
    state_dir: &Path,
    names: &[String],
    now: Timestamp,
) -> io::Result<BTreeMap<String, Timestamp>> {
    let path = state_dir.join("targets.json");
    let mut known: BTreeMap<String, Timestamp> = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
        Err(e) => return Err(e),
    };
    let mut changed = false;
    for name in names {
        if !known.contains_key(name) {
            known.insert(name.clone(), now);
            changed = true;
        }
    }
    if changed {
        fs::create_dir_all(state_dir)?;
        let json = serde_json::to_vec_pretty(&known).map_err(io::Error::other)?;
        write_atomic(&path, &json, true)?;
    }
    Ok(names.iter().map(|n| (n.clone(), known[n])).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_first_time() {
        let dir = tempfile::tempdir().unwrap();
        let t1: Timestamp = "2026-01-01T00:00:00Z".parse().unwrap();
        let t2: Timestamp = "2026-06-01T00:00:00Z".parse().unwrap();
        let a = first_seen(dir.path(), &["a".into()], t1).unwrap();
        assert_eq!(a["a"], t1);
        let b = first_seen(dir.path(), &["a".into(), "b".into()], t2).unwrap();
        assert_eq!(b["a"], t1);
        assert_eq!(b["b"], t2);
    }
}
