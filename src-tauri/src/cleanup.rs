//! Which days a history cleanup takes. It knows nothing of dates, files or other crates, so that
//! Kani can prove it: `proofs/cleanup.rs` holds the contract.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Goes {
    Nothing,
    Recordings,
    Everything,
}

pub struct Rules<D> {
    /// Never touched, whatever the limits say.
    pub today: D,
    /// Days before this go entirely.
    pub keep_text_from: Option<D>,
    /// Recordings from before this go.
    pub keep_audio_from: Option<D>,
    /// Cap on the recordings that stay. 0 = no cap.
    pub max_bytes: u64,
}

/// What goes of each day, in the order given: `days` is every day with the bytes of its
/// recordings, oldest first.
pub fn decide<D: Ord>(days: &[(D, u64)], rules: &Rules<D>) -> Vec<Goes> {
    let before = |day: &D, from: &Option<D>| *day != rules.today && from.as_ref().is_some_and(|from| day < from);
    let by_age = |(day, audio): &(D, u64)| {
        if before(day, &rules.keep_text_from) {
            Goes::Everything
        } else if *audio > 0 && before(day, &rules.keep_audio_from) {
            Goes::Recordings
        } else {
            Goes::Nothing
        }
    };
    let mut goes: Vec<Goes> = days.iter().map(by_age).collect();
    if rules.max_bytes == 0 {
        return goes;
    }

    let mut left: u64 = days.iter().zip(&goes).filter(|(_, goes)| **goes == Goes::Nothing).map(|((_, audio), _)| audio).sum();
    for ((day, audio), goes) in days.iter().zip(&mut goes) {
        if left <= rules.max_bytes {
            break;
        }
        if *goes == Goes::Nothing && *audio > 0 && *day != rules.today {
            left -= audio;
            *goes = Goes::Recordings;
        }
    }
    goes
}
