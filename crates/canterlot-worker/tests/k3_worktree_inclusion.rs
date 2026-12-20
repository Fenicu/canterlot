#![forbid(unsafe_code)]

#[path = "k3_worktree_inclusion/repo.rs"]
mod repo;

use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
};

use repo::{Repo, assert_changes, assert_probes};

const SOURCE: &str = "canterlot/accepted";
const POLICY: &str = "policy.txt";
const MODIFIED: &[(&str, &str)] = &[(POLICY, "M")];

fn policy(reservation: &str, display: &str) -> String {
    format!(
        "reservation={reservation}\n+         pool=shared\n+         slots=4\n+         priority=normal\n+         queue=fifo\n+         audit=enabled\n+         trace=summary\n+         display={display}\n"
    )
}

fn sequential() -> (Repo, String, String) {
    let repo = Repo::new();
    repo.write(POLICY, &policy("off", "compact"));
    let base = repo.commit("base");
    repo.write(POLICY, &policy("on", "compact"));
    let accepted = repo.commit("enable reservation");
    repo.git(&["branch", SOURCE, &accepted]);
    (repo, base, accepted)
}

#[tokio::test]
async fn unrelated_same_file_edit_and_hunk_revert_keep_the_same_legacy_probe() {
    let (repo, base, accepted) = sequential();
    let initial = repo.facts(&base, &accepted, &[SOURCE]).await;
    assert_changes(&initial, &[&accepted], MODIFIED);
    assert_probes(&initial, &[(SOURCE, &accepted, 0, false)]);
    repo.assert_parents(&accepted, &[&base]);
    repo.assert_blob(&base, POLICY, &policy("off", "compact"));
    repo.assert_blob(&accepted, POLICY, &policy("on", "compact"));

    repo.write(POLICY, &policy("on", "wide"));
    let preserved = repo.commit("widen display");
    let kept = repo.facts(&accepted, &preserved, &[SOURCE]).await;
    assert_changes(&kept, &[&preserved], MODIFIED);
    assert_probes(&kept, &[(SOURCE, &accepted, 0, false)]);
    repo.assert_parents(&preserved, &[&accepted]);
    repo.assert_blob(&preserved, POLICY, &policy("on", "wide"));

    repo.git(&["revert", "--no-edit", &accepted]);
    let reverted = repo.resolve("HEAD");
    let lost = repo.facts(&preserved, &reverted, &[SOURCE]).await;
    assert_changes(&lost, &[&reverted], MODIFIED);
    assert_probes(&lost, &[(SOURCE, &accepted, 0, false)]);
    repo.assert_parents(&reverted, &[&preserved]);
    repo.git(&["merge-base", "--is-ancestor", &accepted, &reverted]);
    repo.assert_blob(&reverted, POLICY, &policy("off", "wide"));
    assert_ne!(
        repo.tree(&reverted),
        repo.tree(&base),
        "the unrelated edit survives"
    );
}

#[tokio::test]
async fn same_merge_parents_can_keep_both_contributions_or_drop_one() {
    let repo = Repo::new();
    repo.write(POLICY, &policy("off", "compact"));
    let base = repo.commit("base");

    repo.git(&["switch", "--quiet", "-c", SOURCE, &base]);
    repo.write(POLICY, &policy("on", "compact"));
    let accepted = repo.commit("enable reservation");
    repo.assert_parents(&accepted, &[&base]);
    repo.assert_blob(&accepted, POLICY, &policy("on", "compact"));

    repo.git(&["switch", "--quiet", "main"]);
    repo.write(POLICY, &policy("off", "wide"));
    let target = repo.commit("widen display");
    let before_merge = repo.facts(&base, &target, &[SOURCE]).await;
    assert_changes(&before_merge, &[&target], MODIFIED);
    assert_probes(&before_merge, &[(SOURCE, &accepted, 1, false)]);
    repo.assert_parents(&target, &[&base]);
    repo.assert_blob(&target, POLICY, &policy("off", "wide"));
    assert_eq!(
        repo.git(&["merge-base", &target, &accepted]).trim_end(),
        base
    );

    let reproduced = repo.git(&["merge-tree", "--write-tree", &target, &accepted]);
    repo.assert_blob(reproduced.trim_end(), POLICY, &policy("on", "wide"));
    repo.git(&["merge", "--no-ff", "-m", "preserve both changes", &accepted]);
    let clean = repo.resolve("HEAD");
    let clean_facts = repo.facts(&base, &clean, &[SOURCE]).await;
    assert_changes(&clean_facts, &[&target, &accepted, &clean], MODIFIED);
    assert_probes(&clean_facts, &[(SOURCE, &accepted, 0, false)]);
    repo.assert_parents(&clean, &[&target, &accepted]);
    assert_eq!(repo.tree(&clean), reproduced.trim_end());
    repo.assert_blob(&clean, POLICY, &policy("on", "wide"));

    repo.git(&["switch", "--quiet", "--detach", &target]);
    repo.git(&[
        "merge",
        "--no-ff",
        "-s",
        "ours",
        "-m",
        "discard source tree",
        &accepted,
    ]);
    let discarded = repo.resolve("HEAD");
    let discarded_facts = repo.facts(&base, &discarded, &[SOURCE]).await;
    assert_changes(
        &discarded_facts,
        &[&target, &accepted, &discarded],
        MODIFIED,
    );
    assert_probes(&discarded_facts, &[(SOURCE, &accepted, 0, false)]);
    repo.assert_parents(&discarded, &[&target, &accepted]);
    assert_eq!(repo.tree(&discarded), repo.tree(&target));
    assert_ne!(repo.tree(&discarded), reproduced.trim_end());
    repo.assert_blob(&discarded, POLICY, &policy("off", "wide"));
}

#[tokio::test]
async fn deleting_the_edited_path_leaves_the_accepted_commit_in_history() {
    let (repo, base, accepted) = sequential();
    let included = repo.facts(&base, &accepted, &[SOURCE]).await;
    assert_changes(&included, &[&accepted], MODIFIED);
    assert_probes(&included, &[(SOURCE, &accepted, 0, false)]);
    repo.assert_blob(&accepted, POLICY, &policy("on", "compact"));

    repo.git(&["rm", "--", POLICY]);
    let deleted = repo.commit("remove policy");
    let facts = repo.facts(&accepted, &deleted, &[SOURCE]).await;
    assert_changes(&facts, &[&deleted], &[(POLICY, "D")]);
    assert_probes(&facts, &[(SOURCE, &accepted, 0, false)]);
    repo.assert_parents(&deleted, &[&accepted]);
    assert_eq!(repo.entry(&deleted, POLICY), None);
}

#[tokio::test]
async fn restoring_a_path_undoes_an_accepted_deletion() {
    let repo = Repo::new();
    repo.write("obsolete.txt", "retired setting\n");
    repo.write("guide.txt", "guide\n");
    let base = repo.commit("base");
    repo.assert_blob(&base, "obsolete.txt", "retired setting\n");
    repo.git(&["rm", "--", "obsolete.txt"]);
    let accepted = repo.commit("remove obsolete setting");
    repo.git(&["branch", SOURCE, &accepted]);

    repo.write("guide.txt", "updated guide\n");
    let preserved = repo.commit("update guide");
    let kept = repo.facts(&base, &preserved, &[SOURCE]).await;
    assert_changes(
        &kept,
        &[&accepted, &preserved],
        &[("guide.txt", "M"), ("obsolete.txt", "D")],
    );
    assert_probes(&kept, &[(SOURCE, &accepted, 0, false)]);
    repo.assert_parents(&accepted, &[&base]);
    repo.assert_parents(&preserved, &[&accepted]);
    assert_eq!(repo.entry(&accepted, "obsolete.txt"), None);
    assert_eq!(repo.entry(&preserved, "obsolete.txt"), None);

    repo.git(&["revert", "--no-edit", &accepted]);
    let restored = repo.resolve("HEAD");
    let undone = repo.facts(&preserved, &restored, &[SOURCE]).await;
    assert_changes(&undone, &[&restored], &[("obsolete.txt", "A")]);
    assert_probes(&undone, &[(SOURCE, &accepted, 0, false)]);
    repo.assert_parents(&restored, &[&preserved]);
    assert_eq!(
        repo.entry(&restored, "obsolete.txt"),
        repo.entry(&base, "obsolete.txt")
    );
    repo.assert_blob(&restored, "obsolete.txt", "retired setting\n");
    repo.assert_blob(&restored, "guide.txt", "updated guide\n");
}

#[tokio::test]
async fn an_identical_blob_can_have_a_different_mode_or_type() {
    let repo = Repo::new();
    let path = "selector";
    repo.write(path, "old.txt");
    repo.write("current.txt", "sample payload\n");
    let base = repo.commit("base");
    repo.write(path, "current.txt");
    let accepted = repo.commit("update selector");
    repo.git(&["branch", SOURCE, &accepted]);
    let initial = repo.facts(&base, &accepted, &[SOURCE]).await;
    assert_changes(&initial, &[&accepted], &[(path, "M")]);
    assert_probes(&initial, &[(SOURCE, &accepted, 0, false)]);
    let regular = repo.entry(&accepted, path).expect("regular selector");
    assert_eq!(regular.mode, "100644");
    assert_eq!(regular.kind, "blob");
    repo.assert_blob(&accepted, path, "current.txt");

    fs::set_permissions(repo.path(path), fs::Permissions::from_mode(0o755))
        .expect("set execute bit");
    let executable = repo.commit("make selector executable");
    let mode_change = repo.facts(&accepted, &executable, &[SOURCE]).await;
    assert_changes(&mode_change, &[&executable], &[(path, "M")]);
    assert_probes(&mode_change, &[(SOURCE, &accepted, 0, false)]);
    let entry = repo.entry(&executable, path).expect("executable selector");
    assert_eq!(entry.mode, "100755");
    assert_eq!(entry.oid, regular.oid);
    repo.assert_parents(&executable, &[&accepted]);

    fs::remove_file(repo.path(path)).expect("remove selector file");
    symlink("current.txt", repo.path(path)).expect("create selector symlink");
    let linked = repo.commit("replace selector with a symbolic link");
    let type_change = repo.facts(&executable, &linked, &[SOURCE]).await;
    assert_changes(&type_change, &[&linked], &[(path, "T")]);
    assert_probes(&type_change, &[(SOURCE, &accepted, 0, false)]);
    let entry = repo.entry(&linked, path).expect("symbolic link selector");
    assert_eq!(entry.mode, "120000");
    assert_eq!(entry.kind, "blob");
    assert_eq!(entry.oid, regular.oid);
    repo.assert_blob(&linked, path, "current.txt");
    repo.assert_parents(&linked, &[&executable]);
}

#[tokio::test]
async fn matching_content_at_two_destinations_does_not_identify_a_move() {
    let (repo, _base, accepted) = sequential();
    let source_entry = repo.entry(&accepted, POLICY).expect("accepted policy");
    repo.git(&["mv", "--", POLICY, "first.txt"]);
    let single = repo.commit("move policy to one destination");
    let moved = repo.facts(&accepted, &single, &[SOURCE]).await;
    assert_changes(&moved, &[&single], &[("first.txt", "A"), (POLICY, "D")]);
    assert_probes(&moved, &[(SOURCE, &accepted, 0, false)]);
    repo.assert_parents(&single, &[&accepted]);
    assert_eq!(repo.entry(&single, POLICY), None);
    assert_eq!(
        repo.entry(&single, "first.txt").as_ref(),
        Some(&source_entry)
    );
    assert_eq!(repo.entry(&single, "second.txt"), None);
    repo.assert_blob(&single, "first.txt", &policy("on", "compact"));

    repo.git(&["switch", "--quiet", "--detach", &accepted]);
    repo.git(&["mv", "--", POLICY, "first.txt"]);
    fs::copy(repo.path("first.txt"), repo.path("second.txt")).expect("copy identical policy");
    let ambiguous = repo.commit("replace policy with two identical copies");
    let split = repo.facts(&accepted, &ambiguous, &[SOURCE]).await;
    assert_changes(
        &split,
        &[&ambiguous],
        &[("first.txt", "A"), (POLICY, "D"), ("second.txt", "A")],
    );
    assert_probes(&split, &[(SOURCE, &accepted, 0, false)]);
    repo.assert_parents(&ambiguous, &[&accepted]);
    assert_eq!(repo.entry(&ambiguous, POLICY), None);
    for path in ["first.txt", "second.txt"] {
        assert_eq!(repo.entry(&ambiguous, path).as_ref(), Some(&source_entry));
        repo.assert_blob(&ambiguous, path, &policy("on", "compact"));
    }
}

#[tokio::test]
async fn saved_candidate_stays_readable_after_target_advances_and_source_is_renamed() {
    const RENAMED: &str = "canterlot/renamed";

    let (repo, base, accepted) = sequential();
    repo.write(POLICY, &policy("on", "wide"));
    let candidate = repo.commit("candidate with accepted policy");
    let candidate_tree = repo.tree(&candidate);
    let original = repo.facts(&base, &candidate, &[SOURCE]).await;
    assert_changes(&original, &[&accepted, &candidate], MODIFIED);
    assert_probes(&original, &[(SOURCE, &accepted, 0, false)]);
    assert_eq!(repo.resolve("refs/heads/main"), candidate);
    repo.assert_blob(&candidate, POLICY, &policy("on", "wide"));

    repo.git(&["revert", "--no-edit", &accepted]);
    let tip = repo.resolve("refs/heads/main");
    let current = repo.facts(&base, &tip, &[SOURCE]).await;
    assert_changes(&current, &[&accepted, &candidate, &tip], MODIFIED);
    assert_probes(&current, &[(SOURCE, &accepted, 0, false)]);
    repo.assert_parents(&tip, &[&candidate]);
    repo.assert_blob(&tip, POLICY, &policy("off", "wide"));
    assert_ne!(repo.tree(&tip), candidate_tree);

    repo.git(&["branch", "-m", SOURCE, RENAMED]);
    repo.git(&["switch", "--quiet", "--detach", &candidate]);
    let saved = repo.facts(&base, &candidate, &[SOURCE, RENAMED]).await;
    assert_changes(&saved, &[&accepted, &candidate], MODIFIED);
    assert_probes(
        &saved,
        &[(SOURCE, "", 0, true), (RENAMED, &accepted, 0, false)],
    );
    assert_eq!(repo.resolve("refs/heads/main"), tip);
    assert_eq!(repo.resolve("refs/heads/canterlot/renamed"), accepted);
    assert_eq!(repo.tree(&candidate), candidate_tree);
    repo.assert_blob(&candidate, POLICY, &policy("on", "wide"));
}
