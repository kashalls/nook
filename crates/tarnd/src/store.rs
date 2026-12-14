//! Applied configs, kept as numbered generations so earlier ones stay readable.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub struct Store {
    dir: PathBuf,
}

/// Make a rename in `dir` durable. Windows can't open a directory as a file.
#[cfg(unix)]
fn sync_dir(dir: &Path) -> io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
fn sync_dir(_: &Path) -> io::Result<()> {
    Ok(())
}

fn generation_of(p: &Path) -> Option<u64> {
    p.file_name()?.to_str()?.strip_suffix(".yaml")?.parse().ok()
}

impl Store {
    pub fn open(state_dir: &Path) -> io::Result<Self> {
        let dir = state_dir.join("config");
        fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    fn generations(&self) -> io::Result<Vec<u64>> {
        let mut g: Vec<u64> = fs::read_dir(&self.dir)?
            .filter_map(Result::ok)
            .filter_map(|e| generation_of(&e.path()))
            .collect();
        g.sort_unstable();
        Ok(g)
    }

    /// The newest applied config and its generation, or `None` before the first apply.
    pub fn latest(&self) -> io::Result<Option<(u64, String)>> {
        match self.generations()?.last() {
            Some(&g) => Ok(Some((g, fs::read_to_string(self.path(g))?))),
            None => Ok(None),
        }
    }

    /// Record an applied config; returns its generation. Saving the same config
    /// as the latest generation returns that generation instead of adding one.
    pub fn save(&self, yaml: &str) -> io::Result<u64> {
        if let Some((g, latest)) = self.latest()?
            && latest == yaml
        {
            return Ok(g);
        }
        let next = self.generations()?.last().map_or(1, |g| g + 1);
        let tmp = self.dir.join(format!(".{next:08}.yaml.tmp"));
        let mut f = fs::File::create(&tmp)?;
        f.write_all(yaml.as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp, self.path(next))?;
        sync_dir(&self.dir)?;
        Ok(next)
    }

    fn path(&self, g: u64) -> PathBuf {
        self.dir.join(format!("{g:08}.yaml"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generations_increase() {
        let tmp = tempfile::tempdir().unwrap();
        let s = Store::open(tmp.path()).unwrap();
        assert!(s.latest().unwrap().is_none());
        assert_eq!(s.save("a: 1\n").unwrap(), 1);
        assert_eq!(s.save("a: 2\n").unwrap(), 2);
        assert_eq!(
            s.save("a: 2\n").unwrap(),
            2,
            "unchanged config keeps its generation"
        );
        fs::write(tmp.path().join("config/notes.txt"), "ignored").unwrap();
        let reopened = Store::open(tmp.path()).unwrap();
        assert_eq!(reopened.latest().unwrap(), Some((2, "a: 2\n".into())));
        assert!(tmp.path().join("config/00000001.yaml").exists());
    }
}
