use super::*;

// Save the exact PR and commit before any merge attempt, including across restarts.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Pull {
    pub number: u64,
    pub head: String,
}

impl Pull {
    pub fn url(&self, repo: &str) -> String {
        format!("https://github.com/{repo}/pull/{}", self.number)
    }
}

pub(super) enum Outcome {
    Open(String),
    Wait(Pull, &'static str),
    Blocked(String, &'static str),
    Merged(String, String),
    Stale,
}

const QUERY: &str = r#"query($owner:String!, $name:String!, $number:Int!) {
  repository(owner:$owner, name:$name) {
    pullRequest(number:$number) {
      state isDraft baseRefName baseRefOid headRefName headRefOid
      baseRepository { nameWithOwner } headRepository { nameWithOwner }
      mergeStateStatus mergeable reviewDecision mergeCommit { oid }
      commits(last:1) { nodes { commit {
        oid tree { oid } parents(first:1) { totalCount nodes { oid } }
        statusCheckRollup {
          state
          contexts(first:100) { pageInfo { hasNextPage } nodes {
            ... on CheckRun { status conclusion }
            ... on StatusContext { state }
          }}
        }
      }}}
    }
  }
}"#;

enum Gate {
    Merge,
    Wait(&'static str),
    Block(&'static str),
    Stale,
    Merged(String),
}

fn valid_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

fn gate(
    pr: &V,
    repo: &str,
    base_branch: &str,
    branch: &str,
    pull: &Pull,
    approval: &Approval,
) -> Result<Gate> {
    let same_repo = |field: &str| {
        pr[field]["nameWithOwner"]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case(repo))
    };
    let commit = &pr["commits"]["nodes"][0]["commit"];
    if !same_repo("baseRepository")
        || !same_repo("headRepository")
        || pr["baseRefName"] != base_branch
        || pr["headRefName"] != branch
        || !valid_sha(&pull.head)
        || pr["headRefOid"] != pull.head
        || commit["oid"] != pull.head
        || commit["tree"]["oid"] != approval.tree
        || commit["parents"]["totalCount"] != 1
        || commit["parents"]["nodes"][0]["oid"] != approval.base
    {
        return Ok(Gate::Block(
            "PR destination or reviewed commit changed. Inspect the pull request.",
        ));
    }
    if pr["state"] == "MERGED" {
        let sha = pr["mergeCommit"]["oid"]
            .as_str()
            .filter(|id| valid_sha(id))
            .context("Missing merge commit")?;
        return Ok(Gate::Merged(sha.into()));
    }
    if pr["state"] != "OPEN" || pr["isDraft"] != false {
        return Ok(Gate::Block(
            "The pull request was closed or marked as a draft.",
        ));
    }
    if pr["baseRefOid"] != approval.base {
        return Ok(Gate::Stale);
    }
    if pr["reviewDecision"] == "CHANGES_REQUESTED" {
        return Ok(Gate::Block("A reviewer requested changes."));
    }
    // A null rollup means no CI is configured. Missing fields or partial results fail closed.
    let rollup = commit
        .get("statusCheckRollup")
        .context("Missing GitHub check information")?;
    if !rollup.is_null() {
        let contexts = &rollup["contexts"];
        if contexts["pageInfo"]["hasNextPage"] != false {
            return Ok(Gate::Block(
                "Cannot verify every check. Review the pull request on GitHub.",
            ));
        }
        let mut waiting = false;
        for check in contexts["nodes"]
            .as_array()
            .context("Missing GitHub checks")?
        {
            if let Some(status) = check["status"].as_str() {
                if status != "COMPLETED" {
                    waiting = true;
                } else if check["conclusion"] != "SUCCESS" {
                    return Ok(Gate::Block("A GitHub check did not pass."));
                }
            } else {
                match check["state"].as_str() {
                    Some("SUCCESS") => {}
                    Some("PENDING" | "EXPECTED") => waiting = true,
                    _ => return Ok(Gate::Block("A GitHub status did not pass.")),
                }
            }
        }
        if waiting || rollup["state"] == "PENDING" || rollup["state"] == "EXPECTED" {
            return Ok(Gate::Wait("Waiting for GitHub checks."));
        }
        if rollup["state"] != "SUCCESS" {
            return Ok(Gate::Block("GitHub checks did not pass."));
        }
    }
    if pr["mergeable"] == "CONFLICTING" || pr["mergeStateStatus"] == "DIRTY" {
        return Ok(Gate::Block("GitHub reported a merge conflict."));
    }
    if pr["mergeStateStatus"] != "CLEAN"
        || pr["mergeable"] != "MERGEABLE"
        || !(pr["reviewDecision"].is_null() || pr["reviewDecision"] == "APPROVED")
    {
        return Ok(Gate::Wait("Waiting for GitHub merge requirements."));
    }
    Ok(Gate::Merge)
}

pub(super) fn poll(
    c: &Config,
    dir: &Path,
    repo: &str,
    url: &str,
    branch: &str,
    pull: &Pull,
    approval: &Approval,
) -> Result<Outcome> {
    let (owner, name) = repo.split_once('/').context("Invalid repository")?;
    let input = json!({"query":QUERY,"variables":{"owner":owner,"name":name,"number":pull.number}});
    let raw = call(
        dir,
        "gh",
        &[
            "api",
            "--hostname",
            "github.com",
            "graphql",
            "--method",
            "POST",
            "--input",
            "-",
        ],
        &input.to_string(),
        "Checking the pull request",
    )?;
    let snapshot: V = serde_json::from_str(&raw)?;
    ensure!(
        snapshot.get("errors").is_none(),
        "Incomplete GitHub check results"
    );
    let pr = &snapshot["data"]["repository"]["pullRequest"];
    ensure!(pr.is_object(), "Pull request unavailable");
    let link = pull.url(repo);
    match gate(pr, repo, &c.branch, branch, pull, approval)? {
        Gate::Wait(message) => return Ok(Outcome::Wait(pull.clone(), message)),
        Gate::Block(message) => return Ok(Outcome::Blocked(link, message)),
        Gate::Stale => return Ok(Outcome::Stale),
        Gate::Merged(sha) => return Ok(Outcome::Merged(link, sha)),
        Gate::Merge => {}
    }
    // GitHub's merge endpoint guards only the head atomically. Re-read the base immediately
    // before the request, and never bypass review or queue policies.
    if !base_matches(dir, url, &c.branch, &approval.base)? {
        return Ok(Outcome::Stale);
    }
    enabled(c, repo)?;
    let body = json!({"sha":pull.head,"merge_method":"merge"});
    let endpoint = format!("repos/{repo}/pulls/{}/merge", pull.number);
    let raw = call(
        dir,
        "gh",
        &[
            "api",
            "--hostname",
            "github.com",
            &endpoint,
            "--method",
            "PUT",
            "--input",
            "-",
        ],
        &body.to_string(),
        "Merging the approved pull request",
    )?;
    let result: V = serde_json::from_str(&raw)?;
    ensure!(result["merged"] == true, "GitHub did not confirm the merge");
    let id = result["sha"]
        .as_str()
        .filter(|s| valid_sha(s))
        .context("Missing merge commit")?;
    Ok(Outcome::Merged(link, id.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_reviewed_same_repo_tree_can_merge() -> Result<()> {
        let pull = Pull {
            number: 7,
            head: "a".repeat(40),
        };
        let approval = Approval {
            base: "b".repeat(40),
            tree: "c".repeat(40),
            patch: "d".repeat(64),
            attempts: 0,
            retry_at: Utc::now(),
            pull: Some(pull.clone()),
            initial_wait: true,
            game_gate: None,
        };
        let pr = json!({
            "state":"OPEN","isDraft":false,"baseRefName":"main","headRefName":"stoke/fix-demo",
            "baseRefOid":approval.base,"headRefOid":pull.head,
            "baseRepository":{"nameWithOwner":"org/app"},"headRepository":{"nameWithOwner":"org/app"},
            "mergeable":"MERGEABLE","mergeStateStatus":"CLEAN","reviewDecision":null,
            "commits":{"nodes":[{"commit":{"oid":pull.head,"tree":{"oid":approval.tree},
                "parents":{"totalCount":1,"nodes":[{"oid":approval.base}]},"statusCheckRollup":null}}]}
        });
        let check = |p: &V| gate(p, "org/app", "main", "stoke/fix-demo", &pull, &approval);
        assert!(matches!(check(&pr)?, Gate::Merge));
        for (path, bad) in [
            ("/isDraft", json!(true)),
            ("/state", json!("CLOSED")),
            ("/reviewDecision", json!("CHANGES_REQUESTED")),
            ("/headRepository/nameWithOwner", json!("other/app")),
            ("/baseRepository/nameWithOwner", json!("other/app")),
            ("/headRefName", json!("other")),
            ("/baseRefName", json!("develop")),
            ("/headRefOid", json!("e".repeat(40))),
            ("/commits/nodes/0/commit/tree/oid", json!("f".repeat(40))),
            ("/commits/nodes/0/commit/parents/totalCount", json!(2)),
        ] {
            let mut p = pr.clone();
            *p.pointer_mut(path).unwrap() = bad;
            assert!(matches!(check(&p)?, Gate::Block(_)), "{path}");
        }
        let mut p = pr.clone();
        p["mergeStateStatus"] = "BLOCKED".into();
        assert!(matches!(check(&p)?, Gate::Wait(_)));
        p["baseRefOid"] = "e".repeat(40).into();
        assert!(matches!(check(&p)?, Gate::Stale));
        p["state"] = "MERGED".into();
        p["mergeCommit"] = json!({"oid":"f".repeat(40)});
        assert!(matches!(check(&p)?,Gate::Merged(hash) if hash=="f".repeat(40)));

        let mut p = pr.clone();
        let rollup = "/commits/nodes/0/commit/statusCheckRollup";
        *p.pointer_mut(rollup).unwrap() = json!({"state":"SUCCESS","contexts":{"pageInfo":{"hasNextPage":false},
            "nodes":[{"status":"COMPLETED","conclusion":"SUCCESS"},{"state":"SUCCESS"}]}});
        assert!(matches!(check(&p)?, Gate::Merge));
        p.pointer_mut(rollup).unwrap()["contexts"]["nodes"][0]["status"] = "IN_PROGRESS".into();
        assert!(matches!(check(&p)?, Gate::Wait(_)));
        p.pointer_mut(rollup).unwrap()["contexts"]["nodes"][0] =
            json!({"status":"COMPLETED","conclusion":"FAILURE"});
        assert!(matches!(check(&p)?, Gate::Block(_)));
        Ok(())
    }
}
