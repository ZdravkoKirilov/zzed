//! Zzed: GitHub's per-file "Viewed" state for the pull request of the branch
//! under review, read and written through the GitHub CLI (`gh`), which holds
//! the user's GitHub sign-in. It runs on this machine even for SSH projects:
//! the repository's remote URLs and branch come over the wire, and the
//! sign-in lives here.

use anyhow::{Context as _, Result, anyhow, bail};
use collections::HashMap;
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GitHubRepo {
    pub owner: String,
    pub name: String,
}

#[derive(Clone, Debug)]
pub(crate) struct LinkedPullRequest {
    pub id: String,
    pub number: u64,
    pub url: String,
    /// Viewed state by repository-relative path. GitHub reports a file it
    /// had marked viewed and that changed since as not viewed ("dismissed").
    pub viewed: HashMap<String, bool>,
}

/// The GitHub repositories (origin, then upstream) and the remote branch name
/// that a pull request for the repository's current branch would have.
pub(crate) fn github_target(
    repository: &project::git_store::Repository,
) -> (Vec<GitHubRepo>, Option<String>) {
    let repos = [
        &repository.remote_origin_url,
        &repository.remote_upstream_url,
    ]
    .into_iter()
    .flatten()
    .filter_map(|url| github_repo_from_url(url))
    .fold(Vec::new(), |mut repos, repo| {
        if !repos.contains(&repo) {
            repos.push(repo);
        }
        repos
    });
    let branch = repository.branch.as_ref().map(|branch| {
        branch
            .upstream
            .as_ref()
            .and_then(|upstream| upstream.ref_name.strip_prefix("refs/remotes/"))
            .and_then(|remote_branch| remote_branch.split_once('/'))
            .map(|(_, name)| name.to_string())
            .unwrap_or_else(|| branch.name().to_string())
    });
    (repos, branch)
}

pub(crate) fn github_repo_from_url(url: &str) -> Option<GitHubRepo> {
    let url = url.trim();
    let rest = url
        .strip_prefix("git@github.com:")
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))
        .or_else(|| url.strip_prefix("https://github.com/"))
        .or_else(|| url.strip_prefix("http://github.com/"))
        .or_else(|| url.strip_prefix("git://github.com/"))
        .or_else(|| {
            // https://user@github.com/owner/repo
            let after_scheme = url.strip_prefix("https://")?;
            let (_, rest) = after_scheme.split_once('@')?;
            rest.strip_prefix("github.com/")
        })?;
    let rest = rest.trim_end_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let (owner, name) = rest.split_once('/')?;
    if owner.is_empty() || name.is_empty() || name.contains('/') {
        return None;
    }
    Some(GitHubRepo {
        owner: owner.to_string(),
        name: name.to_string(),
    })
}

/// Finds the open pull request whose head is `branch` in the first of `repos`
/// that has one (origin, then upstream, for pull requests from forks).
pub(crate) async fn find_pull_request(
    repos: Vec<GitHubRepo>,
    branch: String,
) -> Result<Option<LinkedPullRequest>> {
    const FIND: &str = "query($owner: String!, $name: String!, $branch: String!) {
        repository(owner: $owner, name: $name) {
            pullRequests(headRefName: $branch, states: OPEN, first: 1,
                         orderBy: {field: UPDATED_AT, direction: DESC}) {
                nodes { id number url }
            }
        }
    }";
    for repo in repos {
        let response = graphql(
            FIND,
            &[
                ("owner", repo.owner.clone()),
                ("name", repo.name.clone()),
                ("branch", branch.clone()),
            ],
        )
        .await?;
        let Some(node) = response
            .pointer("/data/repository/pullRequests/nodes/0")
            .filter(|node| !node.is_null())
        else {
            continue;
        };
        let id = node["id"]
            .as_str()
            .context("pull request without an id")?
            .to_string();
        let number = node["number"].as_u64().unwrap_or_default();
        let url = node["url"].as_str().unwrap_or_default().to_string();
        let viewed = viewed_files(&id).await?;
        return Ok(Some(LinkedPullRequest {
            id,
            number,
            url,
            viewed,
        }));
    }
    Ok(None)
}

async fn viewed_files(pull_request_id: &str) -> Result<HashMap<String, bool>> {
    const FILES: &str = "query($id: ID!, $cursor: String) {
        node(id: $id) {
            ... on PullRequest {
                files(first: 100, after: $cursor) {
                    pageInfo { hasNextPage endCursor }
                    nodes { path viewerViewedState }
                }
            }
        }
    }";
    let mut viewed = HashMap::default();
    let mut cursor: Option<String> = None;
    loop {
        let mut variables = vec![("id", pull_request_id.to_string())];
        if let Some(cursor) = cursor.take() {
            variables.push(("cursor", cursor));
        }
        let response = graphql(FILES, &variables).await?;
        let files = response
            .pointer("/data/node/files")
            .context("GitHub returned no files for the pull request")?;
        for file in files["nodes"].as_array().into_iter().flatten() {
            if let Some(path) = file["path"].as_str() {
                viewed.insert(
                    path.to_string(),
                    file["viewerViewedState"].as_str() == Some("VIEWED"),
                );
            }
        }
        let page_info = &files["pageInfo"];
        if page_info["hasNextPage"].as_bool() != Some(true) {
            break;
        }
        cursor = page_info["endCursor"].as_str().map(str::to_string);
        if cursor.is_none() {
            break;
        }
    }
    Ok(viewed)
}

pub(crate) async fn set_file_viewed(
    pull_request_id: String,
    path: String,
    viewed: bool,
) -> Result<()> {
    let mutation = if viewed {
        "mutation($id: ID!, $path: String!) {
            markFileAsViewed(input: {pullRequestId: $id, path: $path}) { clientMutationId }
        }"
    } else {
        "mutation($id: ID!, $path: String!) {
            unmarkFileAsViewed(input: {pullRequestId: $id, path: $path}) { clientMutationId }
        }"
    };
    graphql(mutation, &[("id", pull_request_id), ("path", path)]).await?;
    Ok(())
}

pub(crate) async fn graphql(query: &str, variables: &[(&str, String)]) -> Result<Value> {
    let mut command = util::command::new_command("gh");
    command.args(["api", "graphql", "-f"]);
    command.arg(format!("query={query}"));
    for (name, value) in variables {
        command.arg("-f").arg(format!("{name}={value}"));
    }
    let output = command.output().await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            anyhow!("Install the GitHub CLI (gh) and run `gh auth login` to sync with the PR")
        } else {
            anyhow!("Couldn't run gh: {error}")
        }
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("gh: {}", stderr.trim());
    }
    let response: Value =
        serde_json::from_slice(&output.stdout).context("gh returned invalid JSON")?;
    if let Some(error) = response
        .pointer("/errors/0/message")
        .and_then(Value::as_str)
    {
        bail!("GitHub: {error}");
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_github_remote_urls() {
        let expected = Some(GitHubRepo {
            owner: "ZdravkoKirilov".into(),
            name: "zzed".into(),
        });
        for url in [
            "git@github.com:ZdravkoKirilov/zzed.git",
            "ssh://git@github.com/ZdravkoKirilov/zzed.git",
            "https://github.com/ZdravkoKirilov/zzed",
            "https://github.com/ZdravkoKirilov/zzed.git/",
            "https://token@github.com/ZdravkoKirilov/zzed.git",
        ] {
            assert_eq!(github_repo_from_url(url), expected, "{url}");
        }
        assert_eq!(github_repo_from_url("git@gitlab.com:a/b.git"), None);
        assert_eq!(github_repo_from_url("https://github.com/owner"), None);
    }
}
