//! Shared commit-fixture builders for `sync` unit tests.

use super::policy::RangeCommit;

pub(super) fn one_commit(sha: &str, subject: &str, body: &str) -> RangeCommit {
    RangeCommit {
        sha: sha.to_owned(),
        parents: vec!["0000000".to_owned()],
        subject: subject.to_owned(),
        body: Some(body.to_owned()),
        raw_body: body.to_owned(),
        trailers: Vec::new(),
    }
}

pub(super) fn commit_with_trailers(
    sha: &str,
    subject: &str,
    body: &str,
    trailers: Vec<(&str, &str)>,
) -> RangeCommit {
    RangeCommit {
        sha: sha.to_owned(),
        parents: vec!["0000000".to_owned()],
        subject: subject.to_owned(),
        body: Some(body.to_owned()),
        raw_body: body.to_owned(),
        trailers: trailers
            .into_iter()
            .map(|(key, value)| git_marshal_core::commit::Trailer {
                key: key.to_owned(),
                value: value.to_owned(),
            })
            .collect(),
    }
}
