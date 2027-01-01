//! `merge_pr`: merges the run's own PR, once the gates and every check on GitHub pass. It never
//! bypasses the repository's rules (`--admin`), and names the commit it checked, so nothing
//! pushed since goes along.

use super::{DraftPr, NETWORK_LIMIT, REMOTE};
use anyhow::{Context as _, bail, ensure};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const FIELDS: &str = "url,state,isDraft,headRefOid,baseRefName,mergeable,mergeStateStatus,reviewDecision,statusCheckRollup";

/// How long to wait for the checks on GitHub.
#[derive(Debug, Clone)]
pub struct Wait {
    /// Between two looks.
    pub every: Duration,
    /// Before "no checks" means that there are none: GitHub takes a moment to start them.
    pub settle: Duration,
    /// In one call; the model may call again.
    pub limit: Duration,
}

impl Default for Wait {
    fn default() -> Self {
        Self {
            every: Duration::from_secs(10),
            settle: Duration::from_secs(40),
            limit: Duration::from_secs(300),
        }
    }
}

/// What the PR still needs.
#[derive(Debug, PartialEq)]
enum Look {
    Ready,
    Wait(String),
    Refuse(String),
}

impl DraftPr {
    /// Checks everything again and merges the run's PR. The answer is for the model.
    pub async fn merge(&self, local_only: &[String]) -> anyhow::Result<String> {
        let mut passed = self.passed.lock().await;
        let head = self.commits(local_only).await?;
        let remote = self.same_remote().await?;
        let Some(url) = self.existing(remote).await? else {
            bail!("this branch has no open PR; call open_draft_pr first");
        };
        let pr = self.look(&url).await?;
        ensure!(
            pr["headRefOid"] == head.as_str(),
            "the PR does not have the branch's latest commits; call open_draft_pr again, then merge_pr"
        );
        let base = pr["baseRefName"].as_str().unwrap_or_default().to_owned();
        if let Some(b) = &self.base_branch
            && self.remote_branches().await?.contains(b)
        {
            ensure!(
                base == *b,
                "the PR goes into {base}, not into {b}, where the run started; merging it is the user's to do"
            );
        }
        if passed.as_deref() != Some(head.as_str()) {
            self.gates().await?;
            *passed = Some(head.clone());
        }

        let draft = pr["isDraft"] == true;
        if draft {
            let ready = self.gh(&["pr", "ready", &url], None).await?;
            ensure!(
                ready.ok,
                "gh could not mark the PR as ready, so it is not merged: {}",
                ready.err
            );
        }
        self.wait_for_checks(&url, &head, draft).await?;

        let method = self.merge_method(remote).await?;
        let merged = self
            .gh(
                &["pr", "merge", &url, method, "--match-head-commit", &head],
                None,
            )
            .await?;
        ensure!(
            merged.ok,
            "GitHub did not merge the PR, which stays open: {}",
            merged.err
        );
        // With a merge queue, `gh` ends well before the merge.
        let state = self.look(&url).await.map(|v| v["state"].clone());
        if state.is_ok_and(|s| s == "MERGED") {
            Ok(format!("PR merged into {base}: {url}"))
        } else {
            Ok(format!(
                "GitHub accepted the merge but has not finished it (a merge queue?): {url}"
            ))
        }
    }

    /// `origin`, if it still points where it did when the run started.
    pub(super) async fn same_remote(&self) -> anyhow::Result<&str> {
        let Some(remote) = &self.remote else {
            bail!("this repository has no `{REMOTE}` remote, so the commits stay in the worktree");
        };
        let now = self
            .git(&["remote", "get-url", "--push", REMOTE])
            .await
            .unwrap_or_default();
        ensure!(
            now == *remote,
            "`{REMOTE}` does not point where it did when the run started, so nothing was pushed"
        );
        Ok(remote)
    }

    async fn look(&self, url: &str) -> anyhow::Result<Value> {
        let seen = self
            .gh(&["pr", "view", url, "--json", FIELDS], None)
            .await?;
        ensure!(
            seen.ok,
            "gh cannot read the PR, so it is not merged: {}",
            seen.err
        );
        serde_json::from_str(&seen.out).context("gh gave no PR")
    }

    async fn wait_for_checks(&self, url: &str, head: &str, was_draft: bool) -> anyhow::Result<()> {
        let began = Instant::now();
        loop {
            let pr = self.look(url).await?;
            ensure!(
                pr["headRefOid"] == head,
                "someone pushed to the PR meanwhile, so it is not merged"
            );
            let none = pr["statusCheckRollup"].as_array().is_none_or(Vec::is_empty);
            let what = match judge(&pr) {
                Look::Refuse(why) => bail!("{why}"),
                // Marking it ready can start checks of its own.
                Look::Ready if (none || was_draft) && began.elapsed() < self.wait.settle => {
                    "checks may still start".to_owned()
                }
                Look::Ready => return Ok(()),
                Look::Wait(what) => what,
            };
            ensure!(
                began.elapsed() < self.wait.limit,
                "the PR is not merged yet: {what}. Call merge_pr again to go on waiting"
            );
            tokio::time::sleep(self.wait.every).await;
        }
    }

    /// The user's default way to merge here, if the repository allows it, else one it allows.
    async fn merge_method(&self, remote: &str) -> anyhow::Result<&'static str> {
        let seen = self
            .run_gh_json(&[
                "repo",
                "view",
                remote,
                "--json",
                "viewerDefaultMergeMethod,squashMergeAllowed,mergeCommitAllowed,rebaseMergeAllowed",
            ])
            .await?;
        let all = [
            ("SQUASH", "squashMergeAllowed", "--squash"),
            ("MERGE", "mergeCommitAllowed", "--merge"),
            ("REBASE", "rebaseMergeAllowed", "--rebase"),
        ];
        let allowed = || all.iter().filter(|(_, key, _)| seen[*key] == true);
        allowed()
            .find(|(name, _, _)| seen["viewerDefaultMergeMethod"] == *name)
            .or_else(|| allowed().next())
            .map(|(_, _, flag)| *flag)
            .context("the repository allows no way to merge a PR")
    }

    async fn run_gh_json(&self, args: &[&str]) -> anyhow::Result<Value> {
        let ran = tokio::time::timeout(NETWORK_LIMIT, self.gh(args, None))
            .await
            .context("gh took too long")??;
        ensure!(
            ran.ok,
            "gh cannot read the repository, so the PR is not merged: {}",
            ran.err
        );
        serde_json::from_str(&ran.out).context("gh gave no JSON")
    }
}

fn judge(pr: &Value) -> Look {
    let text = |v: &Value, k: &str| v[k].as_str().unwrap_or_default().to_owned();
    if text(pr, "state") != "OPEN" {
        return Look::Refuse("the PR is not open any more".to_owned());
    }
    // A check that ran twice counts once, by its latest run.
    let mut latest: BTreeMap<(String, String), &Value> = BTreeMap::new();
    for c in pr["statusCheckRollup"].as_array().into_iter().flatten() {
        let name = [text(c, "name"), text(c, "context")].concat();
        let at = latest.entry((text(c, "workflowName"), name)).or_insert(c);
        if text(c, "startedAt") >= text(at, "startedAt") {
            *at = c;
        }
    }
    let (mut failed, mut pending) = (Vec::new(), Vec::new());
    for ((_, name), c) in latest {
        // A check run has a status and a conclusion, a commit status only a state.
        let done = c["status"].is_null() || c["status"] == "COMPLETED";
        let result = if c["status"].is_null() {
            text(c, "state")
        } else {
            text(c, "conclusion")
        };
        match result.as_str() {
            _ if !done => pending.push(name),
            "SUCCESS" | "NEUTRAL" | "SKIPPED" => {}
            "PENDING" | "EXPECTED" => pending.push(name),
            _ => failed.push(name),
        }
    }
    if !failed.is_empty() {
        return Look::Refuse(format!(
            "these checks did not pass on GitHub, so the PR is not merged: {}. Fix them, call open_draft_pr, then merge_pr",
            failed.join(", ")
        ));
    }
    if text(pr, "mergeable") == "CONFLICTING" {
        return Look::Refuse(
            "the PR conflicts with its base branch, so it is not merged".to_owned(),
        );
    }
    match text(pr, "reviewDecision").as_str() {
        "REVIEW_REQUIRED" => {
            return Look::Refuse(
                "the repository wants a review first: leave the PR open for a person".to_owned(),
            );
        }
        "CHANGES_REQUESTED" => {
            return Look::Refuse(
                "a reviewer asked for changes, so the PR is not merged".to_owned(),
            );
        }
        _ => {}
    }
    if !pending.is_empty() {
        return Look::Wait(format!("still running: {}", pending.join(", ")));
    }
    if text(pr, "mergeable") != "MERGEABLE" {
        return Look::Wait("GitHub has not said yet whether it can be merged".to_owned());
    }
    if text(pr, "mergeStateStatus") == "BLOCKED" {
        return Look::Refuse(
            "the repository's rules block the merge: leave the PR open for a person".to_owned(),
        );
    }
    Look::Ready
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pr(extra: Value) -> Value {
        let mut v = json!({"state": "OPEN", "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
            "reviewDecision": "", "statusCheckRollup": [
                {"name": "ci", "workflowName": "w", "startedAt": "2", "status": "COMPLETED", "conclusion": "SUCCESS"}]});
        for (k, x) in extra.as_object().into_iter().flatten() {
            v[k] = x.clone();
        }
        v
    }

    #[test]
    fn only_a_green_open_pr_is_ready() {
        let check = |status: &str, conclusion: &str, at: &str| json!({"name": "ci", "workflowName": "w", "startedAt": at, "status": status, "conclusion": conclusion});
        assert_eq!(judge(&pr(json!({}))), Look::Ready);
        // An earlier, cancelled run of the same check does not count.
        let twice = json!([
            check("COMPLETED", "SUCCESS", "2"),
            check("COMPLETED", "CANCELLED", "1")
        ]);
        assert_eq!(judge(&pr(json!({"statusCheckRollup": twice}))), Look::Ready);
        for wait in [
            json!({"statusCheckRollup": [check("IN_PROGRESS", "", "2")]}),
            json!({"statusCheckRollup": [{"context": "ext", "state": "PENDING"}]}),
            json!({"mergeable": "UNKNOWN"}),
        ] {
            assert!(matches!(judge(&pr(wait.clone())), Look::Wait(_)), "{wait}");
        }
        for refuse in [
            json!({"statusCheckRollup": [check("COMPLETED", "FAILURE", "2")]}),
            json!({"statusCheckRollup": [check("COMPLETED", "CANCELLED", "2")]}),
            json!({"statusCheckRollup": [{"context": "ext", "state": "ERROR"}]}),
            json!({"mergeable": "CONFLICTING"}),
            json!({"reviewDecision": "REVIEW_REQUIRED"}),
            json!({"reviewDecision": "CHANGES_REQUESTED"}),
            json!({"mergeStateStatus": "BLOCKED"}),
            json!({"state": "CLOSED"}),
        ] {
            assert!(
                matches!(judge(&pr(refuse.clone())), Look::Refuse(_)),
                "{refuse}"
            );
        }
    }
}
