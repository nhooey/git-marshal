//! Single-commit stack restacking (`git-marshal stack build|publish|status`).

pub mod build;
pub mod model;
pub mod publish;

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use git_marshal_core::forge::{CreatePullRequest, FakeForge, Forge, RepoId};
    use git_marshal_core::journal::JournalFile;
    use jiff::Timestamp;

    use crate::rewrite::{RewriteEdge, RewriteError};
    use crate::stack::build::{
        CherryPickOutcome, StackBuildConfig, StackBuildError, StackBuildOutcome, StackWorktreeEdge,
        build_stack,
    };
    use crate::stack::model::{
        PlannedLayer, StackJournalEvent, StackPlanFile, StopReason, render_status_markdown,
        replay_stack_journal,
    };
    use crate::stack::publish::{
        StackPublishEdge, StackPublishError, StackPublishRequest, publish_stack,
    };
    use crate::sync::RenderOptions;
    use crate::sync::policy::{RangeCommit, SingleCommitPolicy};

    struct FakeWorktreeEdge {
        ranges: BTreeMap<String, (usize, bool)>,
        picks: BTreeMap<String, CherryPickOutcome>,
        failing_oids: Vec<String>,
        lock_hook_calls: Vec<String>,
        updated_branches: Vec<(String, String)>,
        current_oid: String,
    }

    impl StackWorktreeEdge for FakeWorktreeEdge {
        fn prepare_worktree(&mut self, _base_ref: &str) -> Result<String, StackBuildError> {
            self.current_oid = "base000".to_owned();
            Ok("base000".to_owned())
        }

        fn inspect_source_range(
            &self,
            _base_ref: &str,
            source_ref: &str,
        ) -> Result<(usize, bool), StackBuildError> {
            Ok(self.ranges.get(source_ref).copied().unwrap_or((1, false)))
        }

        fn cherry_pick_single(
            &mut self,
            source_ref: &str,
        ) -> Result<CherryPickOutcome, StackBuildError> {
            let outcome = self
                .picks
                .get(source_ref)
                .cloned()
                .unwrap_or(CherryPickOutcome::Empty);
            if let CherryPickOutcome::Applied { ref commit_oid, .. } = outcome {
                self.current_oid = commit_oid.clone();
            }
            Ok(outcome)
        }

        fn run_regenerate(
            &mut self,
            _command: &str,
        ) -> Result<Result<(String, String), String>, StackBuildError> {
            Ok(Err("unused".to_owned()))
        }

        fn run_on_lock_file(
            &mut self,
            command: &str,
        ) -> Result<Result<String, String>, StackBuildError> {
            self.lock_hook_calls.push(command.to_owned());
            Ok(Ok(self.current_oid.clone()))
        }

        fn update_branch(&mut self, branch: &str, commit_oid: &str) -> Result<(), StackBuildError> {
            self.updated_branches
                .push((branch.to_owned(), commit_oid.to_owned()));
            Ok(())
        }

        fn checkout_detached(&mut self, commit_oid: &str) -> Result<(), StackBuildError> {
            self.current_oid = commit_oid.to_owned();
            Ok(())
        }

        fn run_test_command(&self, _command: &str) -> Result<bool, StackBuildError> {
            Ok(!self.failing_oids.contains(&self.current_oid))
        }
    }

    struct FakePublishEdge {
        pushed_new: Vec<String>,
        linked: Vec<Vec<String>>,
    }

    impl RewriteEdge for FakePublishEdge {
        fn archive_branch(&mut self, branch: &str) -> Result<String, RewriteError> {
            Ok(format!("refs/archive/{branch}"))
        }

        fn force_push_with_lease(
            &mut self,
            _branch: &str,
            _expected_remote_oid: &str,
        ) -> Result<(), RewriteError> {
            Ok(())
        }
    }

    impl StackPublishEdge for FakePublishEdge {
        fn push_new_branch(&mut self, branch: &str) -> Result<(), StackPublishError> {
            self.pushed_new.push(branch.to_owned());
            Ok(())
        }

        fn link_stack(&mut self, branches: &[String]) -> Result<(), StackPublishError> {
            self.linked.push(branches.to_vec());
            Ok(())
        }
    }

    #[test]
    fn builds_runs_lock_hook_publishes_and_links_two_layer_stack()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let journal_path = dir.path().join("stack.jsonl");
        let mut journal: JournalFile<StackJournalEvent> = JournalFile::new(&journal_path);

        let plan = StackPlanFile {
            base_branch: "master".to_owned(),
            layers: vec![
                PlannedLayer {
                    id: "layer-1".to_owned(),
                    branch: "feat/one".to_owned(),
                    pr_number: Some(1),
                    source_ref: "src-1".to_owned(),
                    regenerate: None,
                    title: Some("Layer one".to_owned()),
                },
                PlannedLayer {
                    id: "layer-2".to_owned(),
                    branch: "feat/two".to_owned(),
                    pr_number: None,
                    source_ref: "src-2".to_owned(),
                    regenerate: None,
                    title: Some("Layer two".to_owned()),
                },
            ],
        };

        let mut wt_edge = FakeWorktreeEdge {
            ranges: BTreeMap::new(),
            picks: [
                (
                    "src-1".to_owned(),
                    CherryPickOutcome::Applied {
                        commit_oid: "1111111".to_owned(),
                        message: "Add layer one\n\nExplain layer one.".to_owned(),
                    },
                ),
                (
                    "src-2".to_owned(),
                    CherryPickOutcome::Applied {
                        commit_oid: "2222222".to_owned(),
                        message: "Add layer two\n\nExplain layer two.".to_owned(),
                    },
                ),
            ]
            .into_iter()
            .collect(),
            failing_oids: Vec::new(),
            lock_hook_calls: Vec::new(),
            updated_branches: Vec::new(),
            current_oid: String::new(),
        };

        let build_outcome = build_stack(
            &plan,
            &replay_stack_journal(&[]),
            &mut journal,
            &mut wt_edge,
            &StackBuildConfig {
                test_command: Some("true".to_owned()),
                max_tests: 4,
                on_lock_file: Some("relock-adapter".to_owned()),
                ..StackBuildConfig::default()
            },
            Timestamp::UNIX_EPOCH,
        )?;
        assert!(
            matches!(build_outcome, StackBuildOutcome::Built { ref layers } if layers.len() == 2)
        );
        assert_eq!(wt_edge.lock_hook_calls.len(), 2);

        let state = replay_stack_journal(&journal.read_all()?.entries);
        let repo = RepoId::parse("nhooey/git-marshal")?;
        let mut forge = FakeForge::new();
        let _existing_pr1 = forge.create_pull_request(
            &repo,
            &CreatePullRequest {
                title: "Old layer one".to_owned(),
                body: String::new(),
                head_ref: "feat/one".to_owned(),
                base_ref: "master".to_owned(),
                is_draft: false,
            },
        )?;

        let mut pub_edge = FakePublishEdge {
            pushed_new: Vec::new(),
            linked: Vec::new(),
        };
        let published = publish_stack(
            &mut forge,
            &mut pub_edge,
            &mut journal,
            &StackPublishRequest {
                repo: &repo,
                plan: &plan,
                prior_state: &state,
                backup_dir: dir.path(),
                render_opts: &RenderOptions::default(),
                single_commit_policy: &SingleCommitPolicy::default(),
                draft_new: false,
                dry_run: false,
            },
            |_base, oid| {
                Ok(RangeCommit {
                    sha: oid.to_owned(),
                    parents: vec!["base000".to_owned()],
                    subject: format!("Commit {oid}"),
                    body: Some("Clean rationale.".to_owned()),
                    raw_body: "Clean rationale.".to_owned(),
                    trailers: Vec::new(),
                })
            },
            Timestamp::UNIX_EPOCH,
        )?;

        assert_eq!(published.len(), 2);
        assert_eq!(pub_edge.pushed_new, vec!["feat/two".to_owned()]);
        assert_eq!(
            pub_edge.linked,
            vec![vec!["feat/one".to_owned(), "feat/two".to_owned()]]
        );

        let final_state = replay_stack_journal(&journal.read_all()?.entries);
        let md = render_status_markdown(&plan, &final_state);
        assert!(md.contains("published"));
        Ok(())
    }

    #[test]
    fn stops_on_message_lint_and_bisects_test_failures() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let mut journal: JournalFile<StackJournalEvent> =
            JournalFile::new(dir.path().join("stop.jsonl"));

        let plan = StackPlanFile {
            base_branch: "master".to_owned(),
            layers: vec![
                PlannedLayer {
                    id: "layer-1".to_owned(),
                    branch: "feat/one".to_owned(),
                    pr_number: None,
                    source_ref: "src-1".to_owned(),
                    regenerate: None,
                    title: None,
                },
                PlannedLayer {
                    id: "layer-2".to_owned(),
                    branch: "feat/two".to_owned(),
                    pr_number: None,
                    source_ref: "src-2".to_owned(),
                    regenerate: None,
                    title: None,
                },
            ],
        };

        let mut wt_edge = FakeWorktreeEdge {
            ranges: BTreeMap::new(),
            picks: [
                (
                    "src-1".to_owned(),
                    CherryPickOutcome::Applied {
                        commit_oid: "1111111".to_owned(),
                        message: "Layer one".to_owned(),
                    },
                ),
                (
                    "src-2".to_owned(),
                    CherryPickOutcome::Applied {
                        commit_oid: "2222222".to_owned(),
                        message: "Layer two".to_owned(),
                    },
                ),
            ]
            .into_iter()
            .collect(),
            failing_oids: vec!["2222222".to_owned()],
            lock_hook_calls: Vec::new(),
            updated_branches: Vec::new(),
            current_oid: String::new(),
        };

        let outcome = build_stack(
            &plan,
            &replay_stack_journal(&[]),
            &mut journal,
            &mut wt_edge,
            &StackBuildConfig {
                test_command: Some("cargo test".to_owned()),
                max_tests: 4,
                on_lock_file: None,
                ..StackBuildConfig::default()
            },
            Timestamp::UNIX_EPOCH,
        )?;

        assert!(matches!(
            outcome,
            StackBuildOutcome::Stopped(ref stop)
                if stop.reason == StopReason::Test && stop.layer_id == "layer-2"
        ));
        Ok(())
    }

    #[test]
    fn publish_stack_blocks_public_privacy_leak_before_pushing_new_branch()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::stack::publish::StackPublishError;
        use crate::sync::SyncError;
        use git_marshal_core::commit::PublicPrivacyConfig;

        let dir = tempfile::tempdir()?;
        let mut journal: JournalFile<StackJournalEvent> =
            JournalFile::new(dir.path().join("privacy-stop.jsonl"));

        let plan = StackPlanFile {
            base_branch: "master".to_owned(),
            layers: vec![PlannedLayer {
                id: "layer-1".to_owned(),
                branch: "feat/leak".to_owned(),
                pr_number: None,
                source_ref: "src-1".to_owned(),
                regenerate: None,
                title: None,
            }],
        };

        journal.append(&StackJournalEvent::LayerBuilt {
            layer_id: "layer-1".to_owned(),
            branch: "feat/leak".to_owned(),
            commit_oid: "1111111".to_owned(),
            subject: "Reference acme-private-ops".to_owned(),
            recorded_at: Timestamp::UNIX_EPOCH,
        })?;
        let state = replay_stack_journal(&journal.read_all()?.entries);

        let repo = RepoId::parse("acme/public-cli")?;
        let mut forge = FakeForge::new();
        let mut pub_edge = FakePublishEdge {
            pushed_new: Vec::new(),
            linked: Vec::new(),
        };
        let render_opts = RenderOptions {
            public_privacy: Some(
                PublicPrivacyConfig::default().with_private_repositories(["acme-private-ops"]),
            ),
            ..RenderOptions::default()
        };

        let err = publish_stack(
            &mut forge,
            &mut pub_edge,
            &mut journal,
            &StackPublishRequest {
                repo: &repo,
                plan: &plan,
                prior_state: &state,
                backup_dir: dir.path(),
                render_opts: &render_opts,
                single_commit_policy: &SingleCommitPolicy::default(),
                draft_new: false,
                dry_run: false,
            },
            |_base, oid| {
                Ok(RangeCommit {
                    sha: oid.to_owned(),
                    parents: vec!["base000".to_owned()],
                    subject: "Reference acme-private-ops".to_owned(),
                    body: Some("Tested in `/Users/alice/code/repo`.".to_owned()),
                    raw_body: "Tested in `/Users/alice/code/repo`.".to_owned(),
                    trailers: Vec::new(),
                })
            },
            Timestamp::UNIX_EPOCH,
        )
        .err()
        .ok_or("expected StackPublishError::Sync(SyncError::PublicPrivacyLeak)")?;

        assert!(matches!(
            err,
            StackPublishError::Sync(SyncError::PublicPrivacyLeak(_))
        ));
        assert!(pub_edge.pushed_new.is_empty());
        assert!(forge.recorded_actions().is_empty());
        Ok(())
    }
}
