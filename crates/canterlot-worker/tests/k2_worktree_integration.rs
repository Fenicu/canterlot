#![forbid(unsafe_code)]

//! Наблюдения воркера и независимые проверки на одноразовых репозиториях.
//! Команды, которые меняют ссылки в этих проверках, описывают только действия стенда.

use std::{fs, path::Path};

use canterlot_worker::supervisor::git_facts;

#[path = "k2_worktree_integration/fixture.rs"]
mod fixture;

use fixture::{Fixture, SOURCE, TARGET, TARGET_BRANCH, commit_file, git, git_output, isolated};

fn prospective_tree(fx: &Fixture, target: &str) -> String {
    let refs = fx.refs();
    let registrations = fx.registrations();
    let checkouts = fx.checkouts(&[]);
    let tree = git(
        &fx.repo,
        &["merge-tree", "--write-tree", target, &fx.accepted],
    );
    assert_eq!(git(&fx.repo, &["cat-file", "-t", &tree]), "tree");
    assert_eq!(fx.refs(), refs);
    assert_eq!(fx.registrations(), registrations);
    assert_eq!(fx.checkouts(&[]), checkouts);
    println!(
        "Git tree: B={} S={} T={target} tree={tree}; refs={refs:?}",
        fx.base, fx.accepted
    );
    tree
}

#[tokio::test]
async fn fast_forward_fixture_moves_only_the_free_target_to_exact_source() {
    isolated(
        "fast_forward_fixture_moves_only_the_free_target_to_exact_source",
        async |profile| {
            let fx = Fixture::new(profile, "fast-forward").await;
            let facts = fx.facts().await;
            let refs = fx.refs();
            let registrations = fx.registrations();
            let checkouts = fx.checkouts(&[]);
            let t = &fx.base;
            fx.assert_occupied(false);
            assert_eq!(git(&fx.repo, &["merge-base", t, &fx.accepted]), *t);
            assert_eq!(
                git(&fx.repo, &["rev-list", &format!("{t}..{}", fx.accepted)]),
                fx.accepted
            );
            let tree = prospective_tree(&fx, t);
            assert_eq!(tree, fx.tip(&format!("{}^{{tree}}", fx.accepted)));
            assert_eq!(
                git(&fx.repo, &["diff", "--name-status", t, &tree]),
                "A\tchange.txt"
            );
            assert_eq!(
                git(&fx.repo, &["show", &format!("{tree}:change.txt")]),
                "accepted"
            );

            git(&fx.repo, &["update-ref", TARGET, &fx.accepted, t]);

            fx.assert_only_target_changed(refs, t, &fx.accepted);
            assert_eq!(fx.tip(&format!("{TARGET}^{{tree}}")), tree);
            assert_eq!(fx.tip(&format!("{TARGET}^")), *t);
            assert_eq!(fx.registrations(), registrations);
            assert_eq!(fx.checkouts(&[]), checkouts);
            let after = fx.facts().await;
            assert_eq!(after.head_after, facts.head_after);
            assert_eq!(after.merges[0].tip, facts.merges[0].tip);
            assert_eq!(after.merges[1].tip, fx.accepted);
        },
    )
    .await;
}

#[tokio::test]
async fn source_movement_leaves_the_accepted_commit_but_changes_worker_facts() {
    isolated(
        "source_movement_leaves_the_accepted_commit_but_changes_worker_facts",
        async |profile| {
            let fx = Fixture::new(profile, "source-moved").await;
            let before = fx.facts().await;
            let registrations = fx.registrations();
            let checkouts = fx.checkouts(&[]);
            let mut expected = fx.refs();
            let tree = prospective_tree(&fx, &fx.base);
            let s_next = commit_file(&fx.source, "change.txt", "later\n", "source moved");

            let after = fx.facts().await;
            assert_eq!(before.merges[0].tip, fx.accepted);
            assert_eq!(after.merges[0].tip, s_next);
            assert_ne!(
                after.merges[0].tip, before.merges[0].tip,
                "source reference moved"
            );
            assert_eq!(fx.tip(&format!("{SOURCE}^")), fx.accepted);
            assert_eq!(fx.tip(&format!("{}^{{tree}}", fx.accepted)), tree);
            assert_ne!(fx.tip(&format!("{SOURCE}^{{tree}}")), tree);
            assert_eq!(before.merges[1], after.merges[1]);
            assert_eq!(after.merges[1].tip, fx.base);
            assert_eq!(
                expected.insert(SOURCE.into(), s_next.clone()),
                Some(fx.accepted.clone())
            );
            assert_eq!(fx.refs(), expected);
            let after = fx.checkouts(&[]);
            assert_ne!(after[1], checkouts[1]);
            assert_eq!(after[0], checkouts[0]);
            assert_eq!(after[2], checkouts[2]);
            assert_eq!(
                fx.registrations(),
                registrations.replace(
                    &format!("HEAD {}\nbranch {SOURCE}", fx.accepted),
                    &format!("HEAD {s_next}\nbranch {SOURCE}")
                ),
                "only the reported source HEAD should change"
            );
            println!(
                "source race: S={} now={s_next}; T={}; refs={expected:?}",
                fx.accepted, fx.base
            );
        },
    )
    .await;
}

#[tokio::test]
async fn stale_target_compare_and_swap_preserves_the_new_tip() {
    isolated(
        "stale_target_compare_and_swap_preserves_the_new_tip",
        async |profile| {
            let fx = Fixture::new(profile, "target-moved").await;
            let before = fx.facts().await;
            fx.assert_occupied(false);
            let tree = prospective_tree(&fx, &fx.base);
            let target_writer = fx.target_checkout(true);
            let t_next = commit_file(
                &target_writer,
                "target.txt",
                "independent\n",
                "target moved",
            );
            let refs = fx.refs();
            git(&fx.repo, &["update-ref", TARGET, &t_next, &fx.base]);
            fx.assert_only_target_changed(refs, &fx.base, &t_next);
            let after = fx.facts().await;
            assert_eq!(before.merges[1].tip, fx.base);
            assert_eq!(after.merges[1].tip, t_next);
            assert_eq!(before.merges[0], after.merges[0]);

            let refs = fx.refs();
            let registrations = fx.registrations();
            let checkouts = fx.checkouts(&[&target_writer]);
            let result = git_output(&fx.repo, &["update-ref", TARGET, &fx.accepted, &fx.base]);
            assert!(
                !result.status.success(),
                "Git must reject a stale expected tip"
            );
            assert_eq!(fx.tip(TARGET), t_next);
            assert_eq!(fx.tip(&format!("{}^{{tree}}", fx.accepted)), tree);
            assert_eq!(fx.refs(), refs);
            assert_eq!(fx.registrations(), registrations);
            assert_eq!(fx.checkouts(&[&target_writer]), checkouts);
            println!(
                "stale Git update: exit={}; old T={}; new T={t_next}; C={}",
                result.status, fx.base, fx.accepted
            );
        },
    )
    .await;
}

#[tokio::test]
async fn opening_the_target_changes_registration_without_changing_primary_facts() {
    isolated(
        "opening_the_target_changes_registration_without_changing_primary_facts",
        async |profile| {
            let fx = Fixture::new(profile, "occupied").await;
            fx.assert_occupied(false);
            let before = fx.facts().await;
            let refs = fx.refs();
            let registrations = fx.registrations();
            let checkouts = fx.checkouts(&[]);
            let tree = prospective_tree(&fx, &fx.base);

            let destination = fx.target_checkout(false);
            assert_eq!(git(&destination, &["symbolic-ref", "HEAD"]), TARGET);
            let clean = git_facts::collect(&destination, None, &[]).await;
            assert!(clean.available && !clean.dirty);
            assert_eq!(clean.head_after, fx.base);
            assert_ne!(fx.registrations(), registrations);
            assert_eq!(
                fx.facts().await,
                before,
                "primary facts alone do not describe target occupancy"
            );

            fs::write(destination.join("shared.txt"), "staged in destination\n").unwrap();
            git(&destination, &["add", "--", "shared.txt"]);
            fs::write(destination.join("shared.txt"), "unstaged in destination\n").unwrap();
            fs::write(destination.join("new.txt"), "untracked in destination\n").unwrap();
            let occupied = fx.registrations();
            fx.assert_occupied(true);
            let dirty = git_facts::collect(&destination, None, &[]).await;
            assert!(dirty.available && dirty.dirty);
            assert_eq!(dirty.head_after, clean.head_after);
            assert_eq!(fx.checkouts(&[]), checkouts);
            let occupied_trees = fx.checkouts(&[&destination]);
            assert_eq!(fx.facts().await, before);
            assert_eq!(prospective_tree(&fx, &fx.base), tree);
            assert_eq!(fx.refs(), refs);
            assert_eq!(fx.registrations(), occupied);
            assert_eq!(fx.checkouts(&[&destination]), occupied_trees);
            println!(
                "occupancy race: {TARGET} free then clean and dirty in another tree; same T={}",
                fx.base
            );
        },
    )
    .await;
}

async fn diverged(profile: &Path, name: &str) -> (Fixture, String, String, std::path::PathBuf) {
    let fx = Fixture::new(profile, name).await;
    let target_writer = fx.target_checkout(true);
    let t = commit_file(
        &target_writer,
        "target.txt",
        "separate\n",
        "diverged target",
    );
    git(&fx.repo, &["update-ref", TARGET, &t, &fx.base]);
    let facts = fx.facts().await;
    assert_eq!(facts.merges[1].tip, t);
    assert_eq!(git(&fx.repo, &["merge-base", &t, &fx.accepted]), fx.base);
    assert_ne!(t, fx.base);
    assert_ne!(fx.accepted, fx.base);
    assert_eq!(
        git(&fx.repo, &["rev-list", &format!("{t}..{}", fx.accepted)]),
        fx.accepted
    );

    let tree = prospective_tree(&fx, &t);
    assert_eq!(
        git(&fx.repo, &["diff", "--name-status", &t, &tree]),
        "A\tchange.txt"
    );
    for (name, content) in [
        ("change.txt", "accepted"),
        ("target.txt", "separate"),
        ("shared.txt", "common"),
    ] {
        assert_eq!(git(&fx.repo, &["show", &format!("{tree}:{name}")]), content);
    }
    assert_eq!(fx.tip(TARGET), t);
    (fx, t, tree, target_writer)
}

fn merge_object(fx: &Fixture, target: &str, tree: &str) -> String {
    let c = git(
        &fx.repo,
        &[
            "commit-tree",
            tree,
            "-p",
            target,
            "-p",
            &fx.accepted,
            "-m",
            "fixture merge",
        ],
    );
    assert_eq!(
        git(&fx.repo, &["show", "-s", "--format=%P", &c]),
        format!("{target} {}", fx.accepted)
    );
    assert_eq!(fx.tip(&format!("{c}^{{tree}}")), tree);
    assert_eq!(
        git(&fx.repo, &["show", "-s", "--format=%s", &c]),
        "fixture merge"
    );
    assert_ne!(c, fx.accepted);
    assert_ne!(c, target);
    println!(
        "Git merge object: C={c} parents=[{target}, {}] tree={tree}",
        fx.accepted
    );
    c
}

#[tokio::test]
async fn diverged_fixture_separates_object_creation_and_the_ref_update() {
    isolated(
        "diverged_fixture_separates_object_creation_and_the_ref_update",
        async |profile| {
            let (fx, t, tree, target_writer) = diverged(profile, "two-parents").await;
            let refs = fx.refs();
            let registrations = fx.registrations();
            let checkouts = fx.checkouts(&[&target_writer]);

            let c = merge_object(&fx, &t, &tree);
            assert_eq!(fx.refs(), refs, "object creation alone has no ref effect");
            assert_eq!(fx.facts().await.merges[1].tip, t);
            assert_eq!(fx.checkouts(&[&target_writer]), checkouts);
            git(&fx.repo, &["update-ref", TARGET, &c, &t]);
            fx.assert_only_target_changed(refs, &t, &c);
            assert_eq!(fx.facts().await.merges[1].tip, c);
            assert_eq!(fx.registrations(), registrations);
            assert_eq!(fx.checkouts(&[&target_writer]), checkouts);
        },
    )
    .await;
}

#[tokio::test]
async fn conflict_and_unavailable_inputs_leave_refs_and_checkouts_intact() {
    isolated(
        "conflict_and_unavailable_inputs_leave_refs_and_checkouts_intact",
        async |profile| {
            let fx = Fixture::new(profile, "conflict").await;
            let target_writer = fx.target_checkout(true);
            let t = commit_file(&target_writer, "change.txt", "competing\n", "conflict with source");
            git(&fx.repo, &["update-ref", TARGET, &t, &fx.base]);
            let found = fx.facts().await;
            assert_eq!(found.merges[1].tip, t);
            assert_eq!(git(&fx.repo, &["merge-base", &t, &fx.accepted]), fx.base);

            let refs = fx.refs();
            let registrations = fx.registrations();
            let checkouts = fx.checkouts(&[&target_writer]);
            let conflict = git_output(&fx.repo, &[
                "merge-tree", "--write-tree", "--name-only", "-z", &t, &fx.accepted,
            ]);
            assert_eq!(conflict.status.code(), Some(1), "{conflict:?}");
            let mut entries = conflict.stdout.split(|byte| *byte == 0);
            let conflict_tree = std::str::from_utf8(entries.next().unwrap()).unwrap();
            assert_eq!(git(&fx.repo, &["cat-file", "-t", conflict_tree]), "tree");
            assert_eq!(entries.next(), Some(b"change.txt".as_slice()));
            assert_eq!(entries.next(), Some(b"".as_slice()));
            assert_eq!(fx.refs(), refs);
            assert_eq!(fx.checkouts(&[&target_writer]), checkouts);

            let tree = fx.tip(&format!("{t}^{{tree}}"));
            let unrelated = git(&fx.repo, &["commit-tree", &tree, "-m", "unrelated history"]);
            assert_eq!(git_output(&fx.repo, &["merge-base", &unrelated, &fx.accepted]).status.code(), Some(1));
            let absent = "0".repeat(fx.accepted.len());
            assert!(!git_output(&fx.repo, &["cat-file", "-e", &absent]).status.success());
            for input in [&unrelated, &absent] {
                let refused = git_output(&fx.repo, &["merge-tree", "--write-tree", input, &fx.accepted]);
                // Код 1 встречается и без прогноза. У конфликта есть дерево и список путей.
                assert!(refused.status.code().is_some_and(|code| code != 0), "{refused:?}");
                assert!(refused.stdout.is_empty(), "{refused:?}");
                assert!(!refused.stderr.is_empty(), "{refused:?}");
                assert_eq!(fx.refs(), refs);
                assert_eq!(fx.registrations(), registrations);
                assert_eq!(fx.checkouts(&[&target_writer]), checkouts);
                println!("Git preview unavailable: input={input} exit={}", refused.status);
            }
            println!("Git conflict: B={} S={} T={t} path=change.txt scratch_tree={conflict_tree} refs={refs:?}", fx.base, fx.accepted);
        },
    )
    .await;
}

#[tokio::test]
async fn worker_facts_cannot_attribute_equal_tips_to_a_lost_reply() {
    isolated(
        "worker_facts_cannot_attribute_equal_tips_to_a_lost_reply",
        async |profile| {
            for merge in [false, true] {
                let missing = "no reply";
                let external = "independent update";
                let mut observations = Vec::new();
                for (name, writer) in [("unobserved", missing), ("external", external)] {
                    let fx;
                    let t;
                    let c;
                    let mut extra = Vec::new();
                    if merge {
                        let tree;
                        let target_writer;
                        (fx, t, tree, target_writer) =
                            diverged(profile, &format!("{name}-merge")).await;
                        c = merge_object(&fx, &t, &tree);
                        extra.push(target_writer);
                    } else {
                        fx = Fixture::new(profile, &format!("{name}-ff")).await;
                        t = fx.base.clone();
                        let tree = prospective_tree(&fx, &t);
                        assert_eq!(fx.tip(&format!("{}^{{tree}}", fx.accepted)), tree);
                        c = fx.accepted.clone();
                    }
                    let paths: Vec<_> = extra.iter().map(|p| p.as_path()).collect();
                    let before = fx.facts().await;
                    let refs = fx.refs();
                    let registrations = fx.registrations();
                    let checkouts = fx.checkouts(&paths);
                    assert_eq!(before.merges[1].tip, t);
                    fx.assert_occupied(false);
                    if writer == missing {
                        // Тест не использует результат дочерней команды. Эффект виден при чтении ссылки.
                        drop(git_output(&fx.repo, &["update-ref", TARGET, &c, &t]));
                    } else {
                        git(&fx.repo, &["branch", "--force", TARGET_BRANCH, &c]);
                    }
                    fx.assert_only_target_changed(refs, &t, &c);
                    assert_eq!(fx.registrations(), registrations);
                    assert_eq!(fx.checkouts(&paths), checkouts);
                    let after = fx.facts().await;
                    assert_eq!(after.merges[1].tip, c);
                    println!("Git-only history {writer}, merge={merge}: T={t} C={c}");
                    observations.push((before, after, fx.refs()));
                }
                assert_eq!(
                    observations[0], observations[1],
                    "the worker's read surface sees the same facts"
                );
            }
        },
    )
    .await;
}
