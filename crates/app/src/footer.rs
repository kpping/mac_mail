//! The text of the status footer (the bar at the bottom of the window). The left side is the sync status line (see `Controller::set_status`);
//! the right side says what the list shows. No AppKit here, so it is unit-testable.
use mail_core::sidebar::{Group, Node, Scope};

/// "1,234 messages · 12 unread", "1 message", "3 results" for a search.
pub fn right(total: usize, unread: Option<i64>, searching: bool) -> String {
    let n = group(total as u64);
    if searching { return format!("{n} {}", if total == 1 { "result" } else { "results" }); }
    let mut s = format!("{n} {}", if total == 1 { "message" } else { "messages" });
    if let Some(u) = unread.filter(|u| *u > 0) { s += &format!(" · {} unread", group(u as u64)); }
    s
}

/// The unread count the sidebar shows for `scope`, if it has a row.
pub fn unread_for(groups: &[Group], scope: &Scope) -> Option<i64> {
    fn walk(nodes: &[Node], scope: &Scope) -> Option<i64> {
        nodes.iter().find_map(|n| if n.scope.as_ref() == Some(scope) { Some(n.unread) } else { walk(&n.children, scope) })
    }
    groups.iter().find_map(|g| walk(&g.nodes, scope))
}

pub fn group_for_test(n: usize) -> String { group(n as u64) }

fn group(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 { out.push(','); }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use mail_core::sidebar::Role;

    fn node(scope: Option<Scope>, unread: i64, children: Vec<Node>) -> Node {
        Node { title: "x".into(), scope, role: Role::Group, count: 0, unread, children, raw: String::new(), show: true, sync: true, ord: None }
    }

    #[test]
    fn the_right_side_counts_messages_and_unread() {
        assert_eq!(right(0, None, false), "0 messages");
        assert_eq!(right(1, Some(0), false), "1 message");
        assert_eq!(right(1234, Some(12), false), "1,234 messages · 12 unread");
        assert_eq!(right(1, Some(5), true), "1 result", "a search shows results, not folder counts");
        assert_eq!(right(3, None, true), "3 results");
    }

    #[test]
    fn unread_is_found_in_nested_nodes() {
        let g = vec![Group { title: "A".into(), nodes: vec![node(Some(Scope::Unread), 7, vec![]), node(None, 0, vec![node(Some(Scope::Flagged), 3, vec![])])] }];
        assert_eq!(unread_for(&g, &Scope::Flagged), Some(3));
        assert_eq!(unread_for(&g, &Scope::Unread), Some(7));
        assert_eq!(unread_for(&g, &Scope::All), None);
    }
}
