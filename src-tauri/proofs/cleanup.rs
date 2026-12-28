//! Proof that a history cleanup takes what the limits ask for and nothing else, for every history
//! of up to four days, with up to `u64::MAX / 8` bytes of recordings a day (2 exabytes) and any
//! limits. The random tests in `history.rs` go on to longer ones. Run it with
//! `kani src-tauri/proofs/cleanup.rs`.

#[path = "../src/cleanup.rs"]
mod cleanup;

use cleanup::{decide, Goes, Rules};

fn takes_exactly_what_the_limits_ask_for<const DAYS: usize>() {
    // Bounded so that the sizes of all the days still add up.
    let days: [(u32, u64); DAYS] = std::array::from_fn(|_| (kani::any(), kani::any::<u64>() / 8));
    let rules = Rules { today: kani::any(), keep_text_from: kani::any(), keep_audio_from: kani::any(), max_bytes: kani::any() };

    let goes = decide(&days, &rules);
    assert!(goes.len() == DAYS);

    let before = |day: u32, from: Option<u32>| from.is_some_and(|from| day < from);
    let for_size = |i: usize| goes[i] == Goes::Recordings && !before(days[i].0, rules.keep_audio_from);
    let over = |bytes: u64| rules.max_bytes > 0 && bytes > rules.max_bytes;

    // Added up in the order the code does it: the solver takes many times longer otherwise.
    let mut left = 0;
    for i in 0..DAYS {
        if goes[i] == Goes::Nothing || for_size(i) {
            left += days[i].1;
        }
    }
    for i in 0..DAYS {
        if for_size(i) {
            left -= days[i].1;
        }
    }

    let mut newest_for_size = None;
    for i in 0..DAYS {
        let (day, audio) = days[i];
        if day == rules.today {
            assert!(goes[i] == Goes::Nothing, "today is never touched");
            continue;
        }
        assert!((goes[i] == Goes::Everything) == before(day, rules.keep_text_from), "transcripts go by age alone");
        if goes[i] == Goes::Recordings {
            assert!(audio > 0, "only a day with recordings is named");
        }
        if goes[i] == Goes::Nothing && audio > 0 {
            assert!(!before(day, rules.keep_audio_from), "old recordings go");
            assert!(!over(left), "the recordings that stay fit under the cap");
        }
        if for_size(i) {
            newest_for_size = Some(i);
        }
    }

    if let Some(newest) = newest_for_size {
        assert!(over(left + days[newest].1), "no more goes than the cap asks for");
        for i in 0..newest {
            let (day, audio) = days[i];
            assert!(goes[i] != Goes::Nothing || audio == 0 || day == rules.today, "the oldest go first");
        }
    }
}

macro_rules! prove {
    ($($name:ident: $days:literal),*) => {
        $(#[kani::proof]
        #[kani::unwind(6)]
        fn $name() {
            takes_exactly_what_the_limits_ask_for::<$days>()
        })*
    };
}

prove!(one_day: 1, two_days: 2, three_days: 3, four_days: 4);
