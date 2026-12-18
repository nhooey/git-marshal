use std::path::Path;

use git_marshal::guard::pre_push::NoiseCommitReader;
use git_marshal::guard::restore::StatusChecker;

pub struct FakeStatusChecker {
    pub bytes: Vec<u8>,
}

impl FakeStatusChecker {
    pub const fn clean() -> Self {
        Self { bytes: Vec::new() }
    }
}

impl StatusChecker for FakeStatusChecker {
    fn porcelain_status(&self, _repo_dir: &Path, _paths: &[String]) -> Result<Vec<u8>, String> {
        Ok(self.bytes.clone())
    }
}

pub struct FakeNoiseReader {
    pub commits: Vec<(String, String)>,
}

impl FakeNoiseReader {
    pub const fn empty() -> Self {
        Self {
            commits: Vec::new(),
        }
    }
}

impl NoiseCommitReader for FakeNoiseReader {
    fn read_unpushed_commits(&self, _repo_dir: &Path) -> Result<Vec<(String, String)>, String> {
        Ok(self.commits.clone())
    }

    fn read_range_commits(
        &self,
        _repo_dir: &Path,
        _base_rev: &str,
        _head_rev: &str,
    ) -> Result<Vec<(String, String)>, String> {
        Ok(self.commits.clone())
    }
}
