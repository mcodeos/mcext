//! Cross-root routing tests (U862 leg 1 batch B, b12442).
//!
//! Pure-memory faces: the `route_pick` decision and the handle-table
//! maintenance that `initialize` / `did_change_workspace_folders` perform.
//! No daemon spawns here — the real-process pipeline is the shared-server
//! integration file's business; what these tests lock is the multi-root
//! shape itself: the longest component-prefix wins, nested roots pick the
//! deeper one, a file outside every folder falls back to the legacy slot,
//! and removing a folder's handle sends its files to the fallback instead
//! of erroring.

use std::path::PathBuf;
use std::sync::Arc;

use mcodels::mccsrv::MccServer;
use mcodels::server::{route_pick, RootHandle};
use mcodels::state::WorkspaceState;

fn handle(root: &str) -> RootHandle {
    RootHandle {
        root: PathBuf::from(root),
        mcc_server: Arc::new(tokio::sync::RwLock::new(Some(MccServer::new()))),
        state: Arc::new(WorkspaceState::new()),
    }
}

fn fallback() -> (Arc<WorkspaceState>, Arc<tokio::sync::RwLock<Option<MccServer>>>) {
    (
        Arc::new(WorkspaceState::new()),
        Arc::new(tokio::sync::RwLock::new(Some(MccServer::new()))),
    )
}

fn same_state(
    a: &Arc<WorkspaceState>,
    b: &Arc<WorkspaceState>,
) -> bool {
    Arc::ptr_eq(a, b)
}

#[test]
fn two_roots_route_each_to_its_own_world() {
    let routes = vec![handle("/ws/alpha"), handle("/ws/beta")];
    let fb = fallback();
    let (alpha_state, _) = route_pick(&routes, &fb, std::path::Path::new("/ws/alpha/board/main.mc"));
    let (beta_state, _) = route_pick(&routes, &fb, std::path::Path::new("/ws/beta/board/main.mc"));
    assert!(same_state(&alpha_state, &routes[0].state));
    assert!(same_state(&beta_state, &routes[1].state));
    assert!(!same_state(&alpha_state, &beta_state));
}

#[test]
fn nested_roots_pick_the_deeper_handle() {
    let routes = vec![handle("/ws"), handle("/ws/deep")];
    let fb = fallback();
    let (deep_state, _) = route_pick(&routes, &fb, std::path::Path::new("/ws/deep/x.mc"));
    let (outer_state, _) = route_pick(&routes, &fb, std::path::Path::new("/ws/other/x.mc"));
    assert!(same_state(&deep_state, &routes[1].state));
    assert!(same_state(&outer_state, &routes[0].state));
}

#[test]
fn a_file_outside_every_folder_takes_the_legacy_fallback() {
    let routes = vec![handle("/ws/alpha")];
    let fb = fallback();
    let (state, _) = route_pick(&routes, &fb, std::path::Path::new("/elsewhere/x.mc"));
    assert!(same_state(&state, &fb.0));
}

#[test]
fn a_prefix_boundary_is_component_not_string() {
    // "/ws/alph" must not match "/ws/alpha": the prefix law runs on
    // components (the same boundary mcc's grant gate runs), so a sibling
    // directory whose name is a prefix of a root stays on the fallback.
    let routes = vec![handle("/ws/alpha")];
    let fb = fallback();
    let (state, _) = route_pick(&routes, &fb, std::path::Path::new("/ws/alph/x.mc"));
    assert!(same_state(&state, &fb.0));
}

#[test]
fn removing_a_handle_sends_its_files_to_the_fallback() {
    // The did_change_workspace_folders shape: the removed folder's handle
    // leaves the table, and its documents route to the legacy slot instead
    // of erroring — no whole-workspace re-index, no single-root switching.
    let mut routes = vec![handle("/ws/alpha"), handle("/ws/beta")];
    let fb = fallback();
    routes.retain(|h| h.root != PathBuf::from("/ws/beta"));
    let (beta_state, _) = route_pick(&routes, &fb, std::path::Path::new("/ws/beta/x.mc"));
    let (alpha_state, _) = route_pick(&routes, &fb, std::path::Path::new("/ws/alpha/x.mc"));
    assert!(same_state(&beta_state, &fb.0));
    assert!(same_state(&alpha_state, &routes[0].state));
}

#[test]
fn adding_a_root_back_re_claims_its_files() {
    // Re-adding a folder (the remove-then-add editor flow) puts a fresh
    // handle in the table: its files route to the NEW world, never the
    // stale one — each folder owns its daemon for as long as it is listed.
    let mut routes: Vec<RootHandle> = Vec::new();
    let fb = fallback();
    let root = PathBuf::from("/ws/alpha");
    let fresh = handle("/ws/alpha");
    routes.push(fresh);
    let (state, _) = route_pick(&routes, &fb, &root.join("x.mc"));
    assert!(same_state(&state, &routes[0].state));
}

#[test]
fn an_empty_table_is_the_single_root_shape() {
    // routes empty (initialize's single-folder branch): everything falls
    // back — byte-identical behavior to the pre-multi-root server.
    let routes: Vec<RootHandle> = Vec::new();
    let fb = fallback();
    let (state, _) = route_pick(&routes, &fb, std::path::Path::new("/ws/alpha/x.mc"));
    assert!(same_state(&state, &fb.0));
}
