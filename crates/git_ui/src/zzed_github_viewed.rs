//! Zzed: GitHub's per-file "Viewed" state for the pull request of the branch
//! under review, read and written through the GitHub CLI (`gh`), which holds
//! the user's GitHub sign-in. It runs on this machine first, also for SSH and
//! WSL projects, and on the project's machine when it isn't set up here.

use anyhow::{Context as _, Result, anyhow, bail};
use collections::HashMap;
use futures::AsyncWriteExt as _;
use gpui::App;
use project::Project;
use remote::{CommandTemplate, Interactive};
use serde_json::{Value, json};
use util::{ResultExt as _, command::Stdio};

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
    github: &GitHubCli,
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
        let response = github
            .graphql(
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
        let viewed = viewed_files(github, &id).await?;
        return Ok(Some(LinkedPullRequest {
            id,
            number,
            url,
            viewed,
        }));
    }
    Ok(None)
}

async fn viewed_files(github: &GitHubCli, pull_request_id: &str) -> Result<HashMap<String, bool>> {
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
        let response = github.graphql(FILES, &variables).await?;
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
    github: &GitHubCli,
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
    github
        .graphql(mutation, &[("id", pull_request_id), ("path", path)])
        .await?;
    Ok(())
}

/// Runs `gh` on this machine, or where an SSH or WSL project lives when it
/// isn't set up here. On Windows with WSL, `gh` is usually signed in only
/// inside WSL, where the user's terminal runs.
#[derive(Clone, Debug, Default)]
pub(crate) struct GitHubCli {
    project_host: Option<CommandTemplate>,
}

impl GitHubCli {
    pub(crate) fn for_project(project: &Project, cx: &App) -> Self {
        let project_host = project.remote_client().and_then(|remote_client| {
            let remote_client = remote_client.read(cx);
            let (program, args) = if remote_client.path_style().is_posix() {
                // A login shell, so `gh` is found where the user's profile puts it.
                let shell = remote_client.shell().unwrap_or_else(|| "sh".to_string());
                let script = format!("gh {}", GH_ARGS.join(" "));
                (shell, vec!["-l".to_string(), "-c".to_string(), script])
            } else {
                ("gh".to_string(), GH_ARGS.map(str::to_string).to_vec())
            };
            remote_client
                .build_command(
                    Some(program),
                    &args,
                    &HashMap::default(),
                    None,
                    None,
                    Interactive::No,
                )
                .log_err()
        });
        Self { project_host }
    }

    pub(crate) async fn graphql(&self, query: &str, variables: &[(&str, String)]) -> Result<Value> {
        let variables = variables
            .iter()
            .map(|(name, value)| (name.to_string(), Value::from(value.as_str())))
            .collect::<serde_json::Map<_, _>>();
        let body = serde_json::to_vec(&json!({ "query": query, "variables": variables }))?;

        let mut command = util::command::new_command("gh");
        command.args(GH_ARGS);
        let local_error = match run_gh(command, &body).await {
            Ok(response) => return Ok(response),
            Err(error) => error,
        };
        let Some(project_host) = self
            .project_host
            .as_ref()
            .filter(|_| should_try_project_host(&local_error.to_string()))
        else {
            return Err(local_error);
        };
        let mut command = util::command::new_command(&project_host.program);
        command.args(&project_host.args).envs(&project_host.env);
        run_gh(command, &body).await.map_err(|error| {
            if error.to_string() == GH_MISSING {
                local_error
            } else {
                error
            }
        })
    }
}

/// The request goes through stdin: a query on the command line would have to
/// survive the quoting of `wsl.exe`, which lets a shell expand its `$variables`.
const GH_ARGS: [&str; 4] = ["api", "graphql", "--input", "-"];

const GH_MISSING: &str = "Install the GitHub CLI (gh) and run `gh auth login` to sync with the PR";

/// Whether `gh` on this machine couldn't have done anything: it's missing,
/// signed out, or signed in to an account that can't see the repository.
/// Other failures aren't retried, so a merge is never sent twice.
fn should_try_project_host(local_error: &str) -> bool {
    local_error == GH_MISSING
        || local_error.contains("gh auth login")
        || local_error.contains("Could not resolve to a Repository")
}

async fn run_gh(mut command: util::command::Command, body: &[u8]) -> Result<Value> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                anyhow!(GH_MISSING)
            } else {
                anyhow!("Couldn't run gh: {error}")
            }
        })?;
    let mut stdin = child.stdin.take().context("gh has no stdin")?;
    // A `gh` that quits early closes the pipe; its own error says more than that.
    // On Windows writes are buffered, and dropping stdin unflushed loses them.
    let written = match stdin.write_all(body).await {
        Ok(()) => stdin.flush().await,
        error => error,
    };
    drop(stdin);
    let output = child.output().await.context("Couldn't run gh")?;
    if !output.status.success() {
        // The shell's "command not found" when running on the project's host.
        if output.status.code() == Some(127) {
            bail!(GH_MISSING);
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("gh: {}", stderr.trim());
    }
    written.context("Couldn't send the request to gh")?;
    parse_response(&output.stdout)
}

fn parse_response(stdout: &[u8]) -> Result<Value> {
    // A login shell's profile may print something before `gh` does.
    let stdout = String::from_utf8_lossy(stdout);
    let json = stdout
        .find("{\"")
        .and_then(|start| stdout.get(start..))
        .unwrap_or(&stdout);
    let response: Value = serde_json::from_str(json).context("gh returned invalid JSON")?;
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
    fn tries_project_host_only_when_gh_is_not_usable_here() {
        assert!(should_try_project_host(GH_MISSING));
        assert!(should_try_project_host(
            "gh: To get started with GitHub CLI, please run:  gh auth login"
        ));
        assert!(should_try_project_host(
            "gh: Could not resolve to a Repository with the name 'o/r'."
        ));
        assert!(!should_try_project_host(
            "gh: error connecting to api.github.com"
        ));
        assert!(!should_try_project_host(
            "gh: Pull request is not mergeable"
        ));
    }

    #[test]
    fn parses_response_after_shell_profile_output() -> Result<()> {
        let response = parse_response(b"Welcome {name}!\n{\"data\":{\"ok\":true}}")?;
        assert_eq!(response["data"]["ok"], true);
        assert!(parse_response(b"{\"errors\":[{\"message\":\"no\"}]}").is_err());
        Ok(())
    }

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
