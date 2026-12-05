use aelita_apply_patch::ApplyPatchOptions;
use aelita_apply_patch::LOCAL_FS;
use aelita_apply_patch::apply_patch_with_options;
use aelita_path_uri::PathUri;
use pretty_assertions::assert_eq;
use std::fs;

#[tokio::test]
async fn no_follow_applies_regular_files_add_update_move_delete() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let cwd = PathUri::from_host_native_path(root)?;
    let patch = "*** Begin Patch\n*** Add File: new/file.txt\n+original\n*** Update File: new/file.txt\n*** Move to: moved/file.txt\n@@\n-original\n+changed\n*** Add File: remove.txt\n+remove\n*** Delete File: remove.txt\n*** End Patch";
    apply_patch_with_options(
        patch,
        ApplyPatchOptions {
            follow_symlinks: false,
        },
        &cwd,
        &mut Vec::new(),
        &mut Vec::new(),
        LOCAL_FS.as_ref(),
    )
    .await?;
    assert_eq!(
        fs::read_to_string(root.join("moved/file.txt"))?,
        "changed\n"
    );
    assert!(!root.join("new/file.txt").exists());
    assert!(!root.join("remove.txt").exists());
    Ok(())
}

#[cfg(unix)]
mod unix_tests {
    use aelita_apply_patch::ApplyPatchOptions;
    use aelita_apply_patch::LOCAL_FS;
    use aelita_apply_patch::MaybeApplyPatchVerified;
    use aelita_apply_patch::apply_patch;
    use aelita_apply_patch::apply_patch_with_options;
    use aelita_apply_patch::parse_patch;
    use aelita_apply_patch::verify_apply_patch_args;
    use aelita_path_uri::PathUri;
    use pretty_assertions::assert_eq;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[tokio::test]
    async fn no_follow_rejects_leaf_and_ancestor_links_for_every_patch_operation()
    -> anyhow::Result<()> {
        for path in ["link.txt", "linked/victim.txt"] {
            for body in [
                format!("*** Add File: {path}\n+changed"),
                format!("*** Update File: {path}\n@@\n-original\n+changed"),
                format!("*** Delete File: {path}"),
                format!(
                    "*** Update File: {path}\n*** Move to: moved.txt\n@@\n-original\n+changed"
                ),
                format!(
                    "*** Update File: source.txt\n*** Move to: {path}\n@@\n-original\n+changed"
                ),
                "*** Add File: linked/new/nested.txt\n+changed".to_owned(),
                "*** Update File: source.txt\n*** Move to: linked/new/nested.txt\n@@\n-original\n+changed"
                    .to_owned(),
            ] {
                let temp = tempfile::tempdir()?;
                // macOS's temporary directory can itself contain a /var symlink.
                let root = temp.path().canonicalize()?;
                let work = root.join("work");
                let outside = root.join("outside");
                fs::create_dir(&work)?;
                fs::create_dir(&outside)?;
                fs::write(outside.join("victim.txt"), "original\n")?;
                fs::write(work.join("source.txt"), "original\n")?;
                symlink(outside.join("victim.txt"), work.join("link.txt"))?;
                symlink(&outside, work.join("linked"))?;

                let patch = format!("*** Begin Patch\n{body}\n*** End Patch");
                let failure = apply_patch_with_options(
                    &patch,
                    ApplyPatchOptions {
                        follow_symlinks: false,
                    },
                    &PathUri::from_host_native_path(&work)?,
                    &mut Vec::new(),
                    &mut Vec::new(),
                    LOCAL_FS.as_ref(),
                )
                .await
                .expect_err(&body);

                assert!(failure.delta().is_empty(), "{body}");
                assert_eq!(fs::read_to_string(outside.join("victim.txt"))?, "original\n");
                assert_eq!(fs::read_to_string(work.join("source.txt"))?, "original\n");
                assert!(!outside.join("new").exists(), "{body}");
                assert!(!work.join("moved.txt").exists(), "{body}");
                assert!(fs::symlink_metadata(work.join("link.txt"))?.is_symlink());
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn no_follow_rechecks_paths_after_verification() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        fs::create_dir(root.join("approved"))?;
        fs::create_dir(root.join("outside"))?;
        fs::write(root.join("approved/file.txt"), "original\n")?;
        fs::write(root.join("outside/file.txt"), "original\n")?;
        let cwd = PathUri::from_host_native_path(&root)?;
        let patch = "*** Begin Patch\n*** Update File: approved/file.txt\n@@\n-original\n+changed\n*** End Patch";
        let MaybeApplyPatchVerified::Body(action) =
            verify_apply_patch_args(parse_patch(patch)?, &cwd, LOCAL_FS.as_ref()).await
        else {
            panic!("regular-file patch should verify");
        };
        fs::rename(root.join("approved"), root.join("original"))?;
        symlink(root.join("outside"), root.join("approved"))?;

        apply_patch_with_options(
            &action.patch,
            ApplyPatchOptions {
                follow_symlinks: false,
            },
            &cwd,
            &mut Vec::new(),
            &mut Vec::new(),
            LOCAL_FS.as_ref(),
        )
        .await
        .expect_err("swapped ancestor must not be followed");
        assert_eq!(
            fs::read_to_string(root.join("outside/file.txt"))?,
            "original\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("original/file.txt"))?,
            "original\n"
        );
        Ok(())
    }

    #[tokio::test]
    async fn no_follow_applies_regular_files_and_default_still_follows_links() -> anyhow::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let cwd = PathUri::from_host_native_path(&root)?;
        let patch = "*** Begin Patch\n*** Add File: new/file.txt\n+original\n*** Update File: new/file.txt\n*** Move to: moved/file.txt\n@@\n-original\n+changed\n*** Add File: remove.txt\n+remove\n*** Delete File: remove.txt\n*** End Patch";
        apply_patch_with_options(
            patch,
            ApplyPatchOptions {
                follow_symlinks: false,
            },
            &cwd,
            &mut Vec::new(),
            &mut Vec::new(),
            LOCAL_FS.as_ref(),
        )
        .await?;
        assert_eq!(
            fs::read_to_string(root.join("moved/file.txt"))?,
            "changed\n"
        );
        assert!(!root.join("new/file.txt").exists());
        assert!(!root.join("remove.txt").exists());

        symlink(root.join("moved/file.txt"), root.join("link.txt"))?;
        apply_patch(
            "*** Begin Patch\n*** Update File: link.txt\n@@\n-changed\n+followed\n*** End Patch",
            &cwd,
            &mut Vec::new(),
            &mut Vec::new(),
            LOCAL_FS.as_ref(),
        )
        .await?;
        assert_eq!(
            fs::read_to_string(root.join("moved/file.txt"))?,
            "followed\n"
        );
        Ok(())
    }
}

#[cfg(windows)]
mod windows_tests {
    use aelita_apply_patch::ApplyPatchOptions;
    use aelita_apply_patch::LOCAL_FS;
    use aelita_apply_patch::apply_patch;
    use aelita_apply_patch::apply_patch_with_options;
    use aelita_path_uri::PathUri;
    use pretty_assertions::assert_eq;
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    fn create_junction(link: &Path, target: &Path) -> anyhow::Result<()> {
        let output = Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(target)
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "mklink /J failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    #[tokio::test]
    async fn no_follow_rejects_junction_reparse_point_for_every_patch_operation()
    -> anyhow::Result<()> {
        let path = "linked/victim.txt";
        for body in [
            format!("*** Add File: {path}\n+changed"),
            format!("*** Update File: {path}\n@@\n-original\n+changed"),
            format!("*** Delete File: {path}"),
            format!("*** Update File: {path}\n*** Move to: moved.txt\n@@\n-original\n+changed"),
            format!("*** Update File: source.txt\n*** Move to: {path}\n@@\n-original\n+changed"),
            "*** Add File: linked/new/nested.txt\n+changed".to_owned(),
            "*** Update File: source.txt\n*** Move to: linked/new/nested.txt\n@@\n-original\n+changed"
                .to_owned(),
        ] {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            let work = root.join("work");
            let outside = root.join("outside");
            fs::create_dir(&work)?;
            fs::create_dir(&outside)?;
            fs::write(outside.join("victim.txt"), "original\n")?;
            fs::write(work.join("source.txt"), "original\n")?;
            create_junction(&work.join("linked"), &outside)?;

            let patch = format!("*** Begin Patch\n{body}\n*** End Patch");
            let failure = apply_patch_with_options(
                &patch,
                ApplyPatchOptions {
                    follow_symlinks: false,
                },
                &PathUri::from_host_native_path(&work)?,
                &mut Vec::new(),
                &mut Vec::new(),
                LOCAL_FS.as_ref(),
            )
            .await
            .expect_err(&body);

            assert!(failure.delta().is_empty(), "{body}");
            assert_eq!(fs::read_to_string(outside.join("victim.txt"))?, "original\n");
            assert_eq!(fs::read_to_string(work.join("source.txt"))?, "original\n");
            assert!(!outside.join("new").exists(), "{body}");
            assert!(!work.join("moved.txt").exists(), "{body}");
        }

        // Default options still follow directory junctions.
        let temp = tempfile::tempdir()?;
        let work = temp.path().join("work");
        let outside = temp.path().join("outside");
        fs::create_dir(&work)?;
        fs::create_dir(&outside)?;
        fs::write(outside.join("victim.txt"), "original\n")?;
        create_junction(&work.join("linked"), &outside)?;
        apply_patch(
            "*** Begin Patch\n*** Update File: linked/victim.txt\n@@\n-original\n+followed\n*** End Patch",
            &PathUri::from_host_native_path(&work)?,
            &mut Vec::new(),
            &mut Vec::new(),
            LOCAL_FS.as_ref(),
        )
        .await?;
        assert_eq!(
            fs::read_to_string(outside.join("victim.txt"))?,
            "followed\n"
        );

        Ok(())
    }
}
