use std::{
    collections::{hash_map::Entry, HashMap},
    time::{Duration, Instant},
};

use anyhow::{ensure, Context, Result};
use home_proto::{RoomId, SessionId};
use uuid::Uuid;

// A late identification of the same spoken wake must not move the session again.
const DUPLICATE_WAKE: Duration = Duration::from_millis(350);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assignment {
    pub session: SessionId,
    pub room: RoomId,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Handoff {
    pub source: RoomId,
    pub assignment: Assignment,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Presence {
    pub occupied: bool,
    pub confidence: u8,
}

#[derive(Clone, Debug)]
pub struct WakeCandidate {
    pub room: RoomId,
    pub level: u8,
    /// Server receipt time. A remote audio sample clock is only comparable within its own room.
    pub received_at: Instant,
}

#[derive(Debug)]
pub struct WakeDecision {
    pub user: String,
    pub assignment: Option<Assignment>,
    pub previous: Option<RoomId>,
    pub rejected: Vec<RoomId>,
}

struct Election {
    deadline: Instant,
    candidates: Vec<WakeCandidate>,
}

struct Session {
    id: SessionId,
    assignment: Option<Assignment>,
    last_wake: Option<Instant>,
}

/// Tracks connected output endpoints, verified users, and ownership of room audio.
pub struct Arbiter {
    window: Duration,
    rooms: HashMap<RoomId, Option<Presence>>,
    elections: HashMap<String, Election>,
    users: HashMap<String, Session>,
}

impl Arbiter {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            rooms: HashMap::new(),
            elections: HashMap::new(),
            users: HashMap::new(),
        }
    }

    pub fn connect(&mut self, room: RoomId) -> bool {
        if let Entry::Vacant(entry) = self.rooms.entry(room) {
            entry.insert(None);
            true
        } else {
            false
        }
    }

    pub fn disconnect(&mut self, room: &RoomId) {
        self.rooms.remove(room);
        self.elections.retain(|_, election| {
            election
                .candidates
                .retain(|candidate| &candidate.room != room);
            !election.candidates.is_empty()
        });
        for session in self.users.values_mut() {
            if session
                .assignment
                .as_ref()
                .is_some_and(|assignment| &assignment.room == room)
            {
                session.assignment = None;
            }
        }
    }

    pub fn presence(&mut self, room: &RoomId, occupied: bool, confidence: u8) -> bool {
        let Some(current) = self.rooms.get_mut(room) else {
            return false;
        };
        *current = Some(Presence {
            occupied,
            confidence,
        });
        true
    }

    pub fn room_presence(&self, room: &RoomId) -> Option<Presence> {
        self.rooms.get(room).copied().flatten()
    }

    /// Submits a candidate for one verified user. False means the caller should reject this wake.
    pub fn wake(&mut self, user: &str, candidate: WakeCandidate, now: Instant) -> bool {
        if !self.rooms.contains_key(&candidate.room) {
            return false;
        }
        if let Some(last) = self.users.get(user).and_then(|session| session.last_wake) {
            let elapsed = last
                .max(candidate.received_at)
                .duration_since(last.min(candidate.received_at));
            if elapsed < DUPLICATE_WAKE {
                return false;
            }
        }
        let election = self
            .elections
            .entry(user.to_owned())
            .or_insert_with(|| Election {
                deadline: now + self.window,
                candidates: Vec::new(),
            });
        if let Some(previous) = election
            .candidates
            .iter_mut()
            .find(|previous| previous.room == candidate.room)
        {
            if rank(&candidate, previous).is_lt() {
                *previous = candidate;
            }
        } else {
            election.candidates.push(candidate);
        }
        true
    }

    pub fn resolve(&mut self, now: Instant) -> Vec<WakeDecision> {
        let mut ready: Vec<_> = self
            .elections
            .iter()
            .filter(|(_, election)| election.deadline <= now)
            .map(|(user, election)| (election.deadline, user.clone()))
            .collect();
        ready.sort_unstable();
        ready
            .into_iter()
            .map(|(_, user)| {
                let mut election = self.elections.remove(&user).expect("ready election");
                election.candidates.sort_unstable_by(rank);
                let winner = election
                    .candidates
                    .iter()
                    .find(|candidate| self.available(&user, &candidate.room));
                let previous = self
                    .assignment(&user)
                    .map(|assignment| assignment.room.clone());
                let assignment = winner.map(|winner| {
                    let session = self.users.entry(user.clone()).or_insert_with(|| Session {
                        id: SessionId::new(Uuid::new_v4().to_string())
                            .expect("UUID is a valid session identifier"),
                        assignment: None,
                        last_wake: None,
                    });
                    let assignment = Assignment {
                        session: session.id.clone(),
                        room: winner.room.clone(),
                    };
                    session.last_wake = Some(winner.received_at);
                    session.assignment = Some(assignment.clone());
                    assignment
                });
                let rejected = election
                    .candidates
                    .into_iter()
                    .filter_map(|candidate| {
                        if assignment
                            .as_ref()
                            .is_some_and(|winner| winner.room == candidate.room)
                        {
                            None
                        } else {
                            Some(candidate.room)
                        }
                    })
                    .collect();
                WakeDecision {
                    previous: previous.filter(|room| {
                        assignment
                            .as_ref()
                            .is_some_and(|winner| &winner.room != room)
                    }),
                    user,
                    assignment,
                    rejected,
                }
            })
            .collect()
    }

    pub fn assignment(&self, user: &str) -> Option<&Assignment> {
        self.users.get(user)?.assignment.as_ref()
    }

    /// An explicit transfer must not race a wake election for the same user.
    pub fn wake_pending(&self, user: &str) -> bool {
        self.elections.contains_key(user)
    }

    /// Moves the session without changing its ID. The caller controls the source discard and
    /// destination resume messages so playback only starts after source acknowledgement.
    pub fn handoff(&mut self, user: &str, destination: &RoomId) -> Result<Handoff> {
        ensure!(
            self.available(user, destination),
            "destination room is unavailable"
        );
        let assignment = self
            .users
            .get_mut(user)
            .and_then(|session| session.assignment.as_mut())
            .context("user has no active room")?;
        ensure!(
            &assignment.room != destination,
            "session is already in the destination room"
        );
        let source = std::mem::replace(&mut assignment.room, destination.clone());
        Ok(Handoff {
            source,
            assignment: assignment.clone(),
        })
    }

    pub fn release(&mut self, user: &str) {
        if let Some(session) = self.users.get_mut(user) {
            session.assignment = None;
        }
    }

    fn available(&self, user: &str, room: &RoomId) -> bool {
        self.rooms.contains_key(room)
            && !self.users.iter().any(|(owner, session)| {
                owner != user
                    && session
                        .assignment
                        .as_ref()
                        .is_some_and(|assignment| &assignment.room == room)
            })
    }
}

fn rank(left: &WakeCandidate, right: &WakeCandidate) -> std::cmp::Ordering {
    right
        .level
        .cmp(&left.level)
        .then_with(|| left.received_at.cmp(&right.received_at))
        .then_with(|| left.room.as_str().cmp(right.room.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: Duration = Duration::from_millis(25);

    fn candidate(room: &RoomId, level: u8, received_at: Instant) -> WakeCandidate {
        WakeCandidate {
            room: room.clone(),
            level,
            received_at,
        }
    }

    #[test]
    fn loudest_then_earliest_and_distinct_users_own_distinct_rooms() {
        let mut arbiter = Arbiter::new(WINDOW);
        let hall = RoomId::new("hall").unwrap();
        let office = RoomId::new("office").unwrap();
        let kitchen = RoomId::new("kitchen").unwrap();
        for room in [&hall, &office, &kitchen] {
            assert!(arbiter.connect(room.clone()));
        }
        let start = Instant::now();
        assert!(arbiter.wake("a", candidate(&hall, 70, start), start));
        assert!(arbiter.wake(
            "a",
            candidate(&kitchen, 100, start + Duration::from_millis(2)),
            start
        ));
        assert!(arbiter.wake(
            "a",
            candidate(&office, 100, start + Duration::from_millis(3)),
            start
        ));
        assert!(arbiter.wake("b", candidate(&office, 60, start), start));
        assert!(arbiter.wake_pending("a"));
        assert!(arbiter.resolve(start).is_empty());
        let decisions = arbiter.resolve(start + WINDOW);
        assert!(!arbiter.wake_pending("a"));
        assert_eq!(decisions.len(), 2);
        assert_eq!(decisions[0].assignment.as_ref().unwrap().room, kitchen);
        assert_eq!(decisions[0].rejected, vec![office.clone(), hall.clone()]);
        assert_eq!(decisions[1].assignment.as_ref().unwrap().room, office);
        assert_ne!(
            decisions[0].assignment.as_ref().unwrap().session,
            decisions[1].assignment.as_ref().unwrap().session
        );
        assert!(arbiter.handoff("a", &office).is_err());
        assert!(arbiter
            .handoff("a", &RoomId::new("offline").unwrap())
            .is_err());
        let moved = arbiter.handoff("a", &hall).unwrap();
        assert_eq!(moved.source, kitchen);
        assert_eq!(
            moved.assignment.session,
            decisions[0].assignment.as_ref().unwrap().session
        );
        assert_eq!(arbiter.assignment("b").unwrap().room, office);
    }

    #[test]
    fn late_duplicate_cannot_steal_session_and_reconnect_preserves_id() {
        let mut arbiter = Arbiter::new(WINDOW);
        let hall = RoomId::new("hall").unwrap();
        let office = RoomId::new("office").unwrap();
        assert!(arbiter.connect(hall.clone()));
        assert!(arbiter.connect(office.clone()));
        assert!(!arbiter.connect(office.clone()));
        assert!(arbiter.presence(&office, true, 180));
        assert_eq!(
            arbiter.room_presence(&office),
            Some(Presence {
                occupied: true,
                confidence: 180
            })
        );
        let start = Instant::now();
        assert!(arbiter.wake("a", candidate(&hall, 70, start), start));
        let first = arbiter
            .resolve(start + WINDOW)
            .pop()
            .unwrap()
            .assignment
            .unwrap();
        assert!(!arbiter.wake(
            "a",
            candidate(&office, 240, start + Duration::from_millis(10)),
            start + WINDOW
        ));
        arbiter.disconnect(&hall);
        assert!(arbiter.assignment("a").is_none());
        let second = start + Duration::from_secs(1);
        assert!(arbiter.wake("a", candidate(&office, 99, second), second));
        let next = arbiter
            .resolve(second + WINDOW)
            .pop()
            .unwrap()
            .assignment
            .unwrap();
        assert_eq!(first.session, next.session);
        assert_eq!(next.room, office);
    }
}
