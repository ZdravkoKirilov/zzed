use super::*;

#[gpui::test]
async fn test_load_file_bytes_reads_each_version(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(Path::new("/project"), json!({ ".git": {} }))
        .await;
    fs.insert_file("/project/logo.png", b"\x89PNG\0working".to_vec())
        .await;
    fs.insert_file("/project/added.png", b"\x89PNG\0added".to_vec())
        .await;
    fs.set_head_for_repo(
        Path::new("/project/.git"),
        &[("logo.png", "\u{89}PNG\0head".into())],
        "deadbeef",
    );
    fs.set_index_for_repo(
        Path::new("/project/.git"),
        &[
            ("logo.png", "\u{89}PNG\0index".into()),
            ("added.png", "\u{89}PNG\0added".into()),
        ],
    );

    let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    let repository = project.read_with(cx, |project, cx| {
        project.active_repository(cx).expect("repository")
    });

    let load = |path: &str, version: GitFileVersion, cx: &mut TestAppContext| {
        repository.read_with(cx, |repository, cx| {
            repository.load_file_bytes(repo_path(path), version, cx)
        })
    };

    assert_eq!(
        load("logo.png", GitFileVersion::Head, cx).await.unwrap(),
        Some("\u{89}PNG\0head".as_bytes().to_vec())
    );
    assert_eq!(
        load("logo.png", GitFileVersion::Index, cx).await.unwrap(),
        Some("\u{89}PNG\0index".as_bytes().to_vec())
    );
    assert_eq!(
        load("logo.png", GitFileVersion::WorkingTree, cx)
            .await
            .unwrap(),
        Some(b"\x89PNG\0working".to_vec())
    );
    assert_eq!(
        load("added.png", GitFileVersion::Head, cx).await.unwrap(),
        None
    );
    assert_eq!(
        load("deleted.png", GitFileVersion::WorkingTree, cx)
            .await
            .unwrap(),
        None
    );
}
