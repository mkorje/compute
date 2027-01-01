//! Which sessions CRIU can give back to a job's processes.
//!
//! A process can only join a session by being born in it, or start its own. So
//! for one that leads no session, CRIU looks for an ancestor that leads its
//! session, and has those in between call setsid only after their children are
//! there. If the leader has exited, CRIU makes another for a while, but only
//! for children of the job's first process, and it never looks at who below
//! them should call setsid late. It tries all of this at a restore, and saves a
//! job that it cannot restore without a word.
//!
//! This follows prepare_pstree_ids in CRIU 4.3.1.
use std::collections::{HashMap, HashSet};
use std::iter;

use crate::supervise::Process;

/// A process among those below ROOT, the job's first one, whose session CRIU
/// could not restore.
pub fn lost(root: u32, below: &[Process]) -> Option<u32> {
    // The parent and session of each process, as CRIU arranges them.
    let mut arranged = HashMap::from([(root, (0, root))]);
    arranged.extend(
        below
            .iter()
            .map(|process| (process.pid, (process.parent, process.session))),
    );
    let mut made_up = HashSet::new();
    for child in below.iter().filter(|process| process.parent == root) {
        if child.session != root && child.session != child.pid {
            // The leader, or one that CRIU makes up, gives birth to it.
            arranged.entry(child.session).or_insert_with(|| {
                made_up.insert(child.session);
                (root, child.session)
            });
            arranged.insert(child.pid, (child.session, child.session));
        }
    }
    // The session that each process was in when it had its children.
    let mut born = HashMap::new();
    below.iter().map(|process| process.pid).find(|&pid| {
        let (parent, session) = arranged[&pid];
        if session == pid
            || arranged
                .get(&parent)
                .is_some_and(|above| above.1 == session)
        {
            return false;
        }
        // A reading of /proc that changed meanwhile could go in circles.
        let ancestors =
            iter::successors(Some(parent), |pid| arranged.get(pid).map(|above| above.0))
                .take(arranged.len());
        if ancestors.clone().any(|pid| made_up.contains(&pid)) {
            return true;
        }
        for ancestor in ancestors {
            if ancestor == session {
                return false;
            }
            if *born.entry(ancestor).or_insert(session) != session {
                return true;
            }
        }
        true
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Process 1 is the job's first one. The others are (PID, parent, session).
    fn lost(below: &[(u32, u32, u32)]) -> Option<u32> {
        let below: Vec<Process> = below
            .iter()
            .map(|&(pid, parent, session)| Process {
                pid,
                parent,
                session,
                state: b'S',
            })
            .collect();
        super::lost(1, &below)
    }

    #[test]
    fn finds_leaders_that_are_still_there() {
        assert_eq!(lost(&[]), None);
        assert_eq!(lost(&[(2, 1, 1), (3, 2, 3), (4, 3, 3)]), None);
        // 2 called setsid after it had started 3.
        assert_eq!(lost(&[(2, 1, 2), (3, 2, 1)]), None);
        // So did 2 and 3, and the first process had adopted 4 from 2.
        assert_eq!(lost(&[(2, 1, 2), (3, 2, 3), (5, 3, 1), (4, 1, 2)]), None);
    }

    #[test]
    fn finds_lost_leaders_only_below_the_first_process() {
        // Daemons whose leader, 9, has exited.
        assert_eq!(lost(&[(2, 1, 9), (3, 1, 9), (4, 2, 9)]), None);
        assert_eq!(lost(&[(2, 1, 9), (3, 2, 3), (4, 3, 3)]), None);
        // 3 started its own session after it had started 4, which CRIU finds
        // out only where it has made up no leader above them.
        assert_eq!(lost(&[(2, 1, 1), (3, 2, 3), (4, 3, 1)]), None);
        assert_eq!(lost(&[(2, 1, 9), (3, 2, 3), (4, 3, 9)]), Some(4));
        let below = [(2, 1, 9), (3, 2, 3), (4, 3, 4), (5, 4, 3)];
        assert_eq!(lost(&below), Some(5));
        // The parent of 3 has left the session.
        assert_eq!(lost(&[(2, 1, 2), (3, 2, 9)]), Some(3));
        // Another subreaper, 2, has adopted 3.
        assert_eq!(lost(&[(2, 1, 1), (3, 2, 9)]), Some(3));
        // The leader is there, but not above 4.
        assert_eq!(lost(&[(2, 1, 1), (3, 2, 3), (4, 2, 3)]), Some(4));
    }

    #[test]
    fn a_process_had_its_children_in_one_session() {
        // 3 would have to be born in two sessions, 1 and 2.
        let below = [(2, 1, 2), (3, 2, 3), (4, 3, 1), (5, 3, 2)];
        assert_eq!(lost(&below), Some(5));
    }

    #[test]
    fn a_torn_reading_ends() {
        assert!(lost(&[(2, 1, 3), (3, 2, 3), (4, 3, 9)]).is_some());
    }
}
