use std::{path::Path, time::Duration};

use tokio::{process::Command, time::timeout};

async fn pty(scenario: &str) {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/tui_pty.py");
    let output = timeout(
        Duration::from_secs(45),
        Command::new("python3")
            .arg(script)
            .arg(env!("CARGO_BIN_EXE_orch"))
            .arg(scenario)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("bounded PTY scenario")
    .expect("run PTY scenario");
    assert!(
        output.status.success(),
        "{scenario}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn two_sessions_from_the_keyboard_keep_draft_scroll_and_isolate_cancel() {
    pty("flow").await;
}

#[tokio::test]
async fn startup_failure_restores_the_partial_terminal() {
    pty("partial").await;
}

#[tokio::test]
async fn external_signal_restores_terminal() {
    pty("interrupted").await;
}

#[tokio::test]
async fn provider_progress_renews_the_inactivity_deadline() {
    pty("progress").await;
}

#[tokio::test]
async fn enhanced_keyboard_handles_shift_enter_and_restores_the_protocol() {
    pty("enhanced_keyboard").await;
}

#[tokio::test]
async fn scroll_is_scoped_to_history_and_arrows_edit_the_draft() {
    pty("chat_input").await;
}

#[tokio::test]
async fn selection_copies_only_history_to_the_terminal_clipboard() {
    pty("select_history").await;
}

#[tokio::test]
async fn workspace_read_grants_stay_in_the_session_and_preserve_path_checks() {
    pty("workspace_reads").await;
}

#[tokio::test]
async fn restarting_restores_sessions_and_repairs_an_interrupted_turn() {
    pty("persistence").await;
}

#[tokio::test]
async fn journal_failure_is_visible_and_prevents_unsaved_turns() {
    pty("journal_write_failure").await;
}

#[tokio::test]
async fn journal_rejects_concurrent_writers_and_unsupported_versions() {
    pty("journal_exclusive_and_versioned").await;
}

#[tokio::test]
async fn saved_agy_profiles_do_not_extend_or_persist_workspace_read_grants() {
    pty("journal_read_permission").await;
}

#[tokio::test]
async fn confirmed_session_deletion_removes_only_the_selected_session() {
    pty("delete_session").await;
}

#[tokio::test]
async fn restarting_finishes_a_pending_session_deletion() {
    pty("resume_deletion_cleanup").await;
}

#[tokio::test]
async fn git_status_follows_the_selected_session_and_refreshes_after_edits() {
    pty("git_status").await;
}

#[tokio::test]
async fn slow_git_status_does_not_block_input_and_is_reaped() {
    pty("slow_git_status").await;
}

#[tokio::test]
async fn queued_messages_batch_in_background_and_restore_on_failure_or_exit() {
    pty("message_queue").await;
}

#[tokio::test]
async fn queue_count_fits_narrow_input() {
    pty("queue_width").await;
}

#[tokio::test]
async fn queue_count_survives_long_permission() {
    pty("queue_permission").await;
}
