//! Switching layouts with tabs open: every open tab moves into the new
//! arrangement as it is, a running agent and a file with unsaved changes
//! included. None closes and none starts again.
//!
//! The tabs a layout was saved with are places: an open tab running the same
//! program (or showing the same file) takes one over. Any other goes to the
//! default group of its kind, else beside the layout's own tabs of its kind,
//! else to a group with no kind of its own. A tab of the layout that no open
//! one stands in for opens anew, so going back and forth between layouts
//! does not pile up tabs.

use std::collections::HashMap;

use serde_json::Value;

use crate::{
    defaults::{Defaults, GroupDefault, Kind},
    layout::{Node, NodeId, PaneId, Tree},
    pane::PaneState,
    terminal::{TERMINAL, saved_agent},
    workspace::LayoutState,
};

/// `layout` holding the tabs of `open`, which keep their ids. Its own ids are
/// raised by `past`, which no id of `open` reaches. The panes described in
/// what comes back are the ones to make; the others are open already.
///
/// Both come as presets keep them (`saved_layout::shareable`), so their tabs
/// can be compared.
pub fn switch(layout: &LayoutState, open: &LayoutState, past: u64) -> LayoutState {
    let mut tree = layout.tree();
    tree.shift(past);
    let defaults = layout
        .defaults
        .iter()
        .map(|d| GroupDefault {
            kind: d.kind,
            node: d.node + past,
        })
        .collect();
    let defaults = Defaults::from_saved(defaults, &tree);
    let mut places: HashMap<PaneId, PaneState> = layout
        .panes
        .iter()
        .map(|(id, state)| (id + past, state.clone()))
        .collect();
    let mut active = layout
        .active
        .map(|id| id + past)
        .filter(|id| tree.find(*id).is_some_and(Node::is_group))
        .or_else(|| tree.groups().first().copied())
        .unwrap_or(tree.root.id());
    // Worked out while the layout's own tabs are all in it.
    let homes = Kind::ALL.map(|kind| (kind, home(kind, &tree, &defaults, &places, active)));

    let was = Tree::with_floats(open.root.clone(), open.floats.clone());
    let nothing = PaneState {
        kind: String::new(),
        data: Value::Null,
    };
    let tab = |id: PaneId| open.panes.get(&id).unwrap_or(&nothing);

    // Which place each open tab takes over: the closest likeness first, and
    // of equal places one in a group for its kind.
    let mut free = tree.panes();
    free.retain(|id| places.contains_key(id));
    free.sort_by_key(|id| !in_its_group(*id, &places[id], &tree, &defaults));
    let mut waiting = was.panes();
    let mut taken: HashMap<PaneId, PaneId> = HashMap::new();
    for alike in [same_folder, same, any_shell] {
        waiting.retain(|id| {
            let Some(ix) = free
                .iter()
                .position(|place| alike(tab(*id), &places[place]))
            else {
                return true;
            };
            taken.insert(*id, free.remove(ix));
            false
        });
    }

    let mut others = Vec::new();
    for id in was.panes() {
        if let Some(place) = taken.get(&id) {
            let here = in_its_group(*place, tab(id), &tree, &defaults);
            places.remove(place);
            if here && tree.replace_tab(*place, id) {
                continue;
            }
            tree.remove_tab(*place);
        }
        others.push(id);
    }
    for id in others {
        let kind = kind_of(tab(id));
        let group = homes
            .iter()
            .find(|(of, _)| *of == kind)
            .map_or(active, |(_, group)| *group);
        tree.add_tab(group, id, None, false);
    }

    // What was in view stays in view, the active tab above all.
    for group in was.groups() {
        if let Some(shown) = was.active_tab(group) {
            tree.activate(shown);
        }
    }
    let looked_at = open.active.and_then(|group| was.active_tab(group));
    if let Some(shown) = looked_at {
        tree.activate(shown);
        active = tree.group_of(shown).unwrap_or(active);
    }

    let made = tree.panes();
    places.retain(|id, _| made.contains(id));
    LayoutState {
        root: tree.root,
        panes: places,
        defaults: defaults.saved(),
        active: Some(active),
        floats: tree.floats,
    }
}

/// The kind of tab `state` is, for the default groups.
fn kind_of(state: &PaneState) -> Kind {
    if state.kind != TERMINAL {
        Kind::Files
    } else if saved_agent(&state.data) {
        Kind::Agents
    } else {
        Kind::Terminals
    }
}

/// Whether the layout has tab `id`, `state`, in a group its kind may go to.
fn in_its_group(id: PaneId, state: &PaneState, tree: &Tree, defaults: &Defaults) -> bool {
    tree.group_of(id)
        .is_some_and(|group| defaults.allows(group, kind_of(state)))
}

/// Where the open tabs of `kind` go that take over no place in the layout.
fn home(
    kind: Kind,
    tree: &Tree,
    defaults: &Defaults,
    places: &HashMap<PaneId, PaneState>,
    active: NodeId,
) -> NodeId {
    tree.groups()
        .into_iter()
        .filter(|group| defaults.allows(*group, kind))
        .find(|group| {
            tree.tabs(*group)
                .iter()
                .any(|id| places.get(id).is_some_and(|state| kind_of(state) == kind))
        })
        .or_else(|| defaults.target(tree, kind, Some(active)))
        // Every group is for another kind.
        .unwrap_or(active)
}

/// What tells one tab from another of its kind, as saved.
const IDENTITY: &[&str] = &[
    "program", "path", "untitled", "staged", "hash", "id", "view",
];

fn same(open: &PaneState, place: &PaneState) -> bool {
    let field = |state: &PaneState, key: &str| state.data.get(key).cloned().unwrap_or_default();
    open.kind == place.kind
        && kind_of(open) == kind_of(place)
        && IDENTITY
            .iter()
            .all(|key| field(open, key) == field(place, key))
}

fn same_folder(open: &PaneState, place: &PaneState) -> bool {
    same(open, place) && open.data.get("cwd") == place.data.get("cwd")
}

/// A layout's plain shell: any terminal does, whatever was started in it.
fn any_shell(open: &PaneState, place: &PaneState) -> bool {
    kind_of(open) == Kind::Terminals
        && kind_of(place) == Kind::Terminals
        && place.data.get("program").is_none_or(Value::is_null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// No id in the tests' layouts reaches this.
    const PAST: u64 = 1000;

    fn layout(value: Value) -> LayoutState {
        serde_json::from_value(value).unwrap()
    }

    fn agent(program: &str) -> Value {
        json!({ "kind": "Terminal", "data": { "cwd": ".", "program": program, "agent": true, "resume": program } })
    }

    fn shell(cwd: &str) -> Value {
        json!({ "kind": "Terminal", "data": { "cwd": cwd, "program": null, "agent": false } })
    }

    fn file(path: &str) -> Value {
        json!({ "kind": "File", "data": { "path": path } })
    }

    fn group(id: u64, tabs: &[u64]) -> Value {
        json!({ "type": "group", "id": id, "tabs": tabs, "active": 0 })
    }

    fn row(id: u64, children: Vec<Value>) -> Value {
        let sizes = vec![1.0 / children.len() as f32; children.len()];
        json!({ "type": "split", "id": id, "axis": "horizontal", "children": children, "sizes": sizes })
    }

    /// Files (group 1), agents (2) and terminals (3), each group for its kind.
    fn areas() -> LayoutState {
        layout(json!({
            "root": row(10, vec![group(1, &[]), group(2, &[]), group(3, &[])]),
            "defaults": [
                { "kind": "files", "node": 1 },
                { "kind": "agents", "node": 2 },
                { "kind": "terminals", "node": 3 }
            ],
            "active": 1
        }))
    }

    /// Two files, two agents and a shell, all in one group; the second agent
    /// is looked at.
    fn open() -> LayoutState {
        layout(json!({
            "root": { "type": "group", "id": 1, "tabs": [100, 101, 102, 103, 104], "active": 3 },
            "panes": {
                "100": file("a.rs"), "101": agent("claude"), "102": shell("."),
                "103": agent("codex"), "104": file("b.rs")
            },
            "active": 1
        }))
    }

    fn tree(state: &LayoutState) -> Tree {
        Tree::with_floats(state.root.clone(), state.floats.clone())
    }

    /// Every tab of `open` is in `next` once, and none is made again.
    fn assert_kept(open: &LayoutState, next: &LayoutState) {
        let tabs = tree(next).panes();
        for id in tree(open).panes() {
            assert_eq!(tabs.iter().filter(|tab| **tab == id).count(), 1, "tab {id}");
            assert!(!next.panes.contains_key(&id), "tab {id} would start again");
        }
        for id in &tabs {
            let known = open.panes.contains_key(id) || next.panes.contains_key(id);
            assert!(known, "tab {id} has nothing behind it");
        }
    }

    #[test]
    fn tabs_go_to_the_groups_for_their_kind() {
        let next = switch(&areas(), &open(), PAST);
        assert_kept(&open(), &next);
        let tree = tree(&next);
        assert_eq!(tree.tabs(PAST + 1), &[100, 104]);
        assert_eq!(tree.tabs(PAST + 2), &[101, 103]);
        assert_eq!(tree.tabs(PAST + 3), &[102]);
        assert!(next.panes.is_empty());
        assert_eq!(next.defaults.len(), 3);
        // The tab looked at still is.
        assert_eq!(next.active, Some(PAST + 2));
        assert_eq!(tree.active_tab(PAST + 2), Some(103));
    }

    #[test]
    fn tabs_stay_when_no_group_is_for_them() {
        // Every group is for files: the agents go to the layout's active one.
        let only_files = layout(json!({
            "root": row(10, vec![group(1, &[]), group(2, &[])]),
            "defaults": [{ "kind": "files", "node": 1 }, { "kind": "files", "node": 2 }],
            "active": 2
        }));
        let next = switch(&only_files, &open(), PAST);
        assert_kept(&open(), &next);
        assert_eq!(tree(&next).tabs(PAST + 2), &[100, 101, 102, 103, 104]);
    }

    #[test]
    fn tabs_go_beside_the_layouts_own_of_their_kind() {
        // No default groups: the agents are where the layout has an agent.
        let two = layout(json!({
            "root": row(10, vec![group(1, &[20]), group(2, &[21])]),
            "panes": { "20": shell("."), "21": agent("claude") },
            "active": 1
        }));
        let next = switch(&two, &open(), PAST);
        assert_kept(&open(), &next);
        let tree = tree(&next);
        assert_eq!(tree.tabs(PAST + 2), &[101, 103]);
        assert_eq!(tree.tabs(PAST + 1), &[102, 100, 104]);
        assert!(next.panes.is_empty());
    }

    #[test]
    fn an_open_tab_stands_in_for_the_layouts() {
        let mut saved = areas();
        saved.root = serde_json::from_value(row(
            10,
            vec![group(1, &[]), group(2, &[20, 21, 22]), group(3, &[23])],
        ))
        .unwrap();
        saved.panes = serde_json::from_value(json!({
            "20": agent("codex"), "21": agent("claude"), "22": agent("claude"), "23": shell("src")
        }))
        .unwrap();
        let next = switch(&saved, &open(), PAST);
        assert_kept(&open(), &next);
        let first = tree(&next);
        // Only the second claude has to start; the shell elsewhere will do.
        assert_eq!(first.tabs(PAST + 2), &[103, 101, PAST + 22]);
        assert_eq!(first.tabs(PAST + 3), &[102]);
        assert_eq!(next.panes.keys().collect::<Vec<_>>(), [&(PAST + 22)]);

        // Switching to it again starts nothing more.
        let mut now = next.clone();
        now.panes.extend(open().panes);
        let again = switch(&saved, &now, 2 * PAST);
        assert_kept(&now, &again);
        assert!(again.panes.is_empty());
        assert_eq!(tree(&again).panes().len(), first.panes().len());
    }

    #[test]
    fn an_agent_saved_among_the_files_goes_to_the_agents() {
        let mut saved = areas();
        saved.root = serde_json::from_value(row(
            10,
            vec![group(1, &[20]), group(2, &[21]), group(3, &[])],
        ))
        .unwrap();
        saved.panes =
            serde_json::from_value(json!({ "20": agent("claude"), "21": agent("claude") }))
                .unwrap();
        let mut now = open();
        now.panes.insert(103, now.panes[&101].clone());
        let next = switch(&saved, &now, PAST);
        assert_kept(&now, &next);
        assert_eq!(tree(&next).tabs(PAST + 1), &[100, 104]);
        assert_eq!(tree(&next).tabs(PAST + 2), &[101, 103]);
        assert!(next.panes.is_empty());
    }

    #[test]
    fn shells_keep_to_their_folders() {
        let saved = layout(json!({
            "root": row(10, vec![group(1, &[20]), group(2, &[21])]),
            "panes": { "20": shell("web"), "21": shell("api") }
        }));
        let now = layout(json!({
            "root": group(1, &[100, 101]),
            "panes": { "100": shell("api"), "101": shell("web") },
            "active": 1
        }));
        let next = switch(&saved, &now, PAST);
        assert_kept(&now, &next);
        assert_eq!(tree(&next).tabs(PAST + 1), &[101]);
        assert_eq!(tree(&next).tabs(PAST + 2), &[100]);
    }

    #[test]
    fn floating_windows_come_and_go_without_their_tabs() {
        let mut floating = areas();
        floating.root = serde_json::from_value(group(1, &[])).unwrap();
        floating.floats =
            serde_json::from_value(json!([{ "id": 30, "root": group(2, &[]) }])).unwrap();
        let out = switch(&floating, &open(), PAST);
        assert_kept(&open(), &out);
        let there = tree(&out);
        assert_eq!(there.tabs(PAST + 2), &[101, 103]);
        assert_eq!(there.float_of(PAST + 2), Some(PAST + 30));

        // And back into the main window.
        let mut now = out.clone();
        now.panes = open().panes;
        let back = switch(&areas(), &now, 2 * PAST);
        assert_kept(&now, &back);
        assert!(back.floats.is_empty());
    }

    #[test]
    fn a_reset_keeps_every_tab() {
        let now = {
            let mut now = switch(&areas(), &open(), PAST);
            now.panes = open().panes;
            now
        };
        let next = switch(&LayoutState::empty(), &now, 2 * PAST);
        assert_kept(&now, &next);
        assert!(matches!(&next.root, Node::Group { tabs, .. } if tabs.len() == 5));
        assert!(next.defaults.is_empty());
        let tree = tree(&next);
        assert_eq!(tree.active_tab(tree.root.id()), Some(103));
    }
}
