//! The Stop gate's verdict: block, release, or release anyway after too many blocks in a row.

use super::Message;

/// What the Stop's checks found: the first failing one, or nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopStep {
    Failed(Message),
    AllGreen,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopVerdict {
    Block(Message),
    Release,
    /// The `max_blocks`-th block in a row: stop anyway, warn and record an incident.
    ForcedRelease(Message),
}

/// Counts consecutive blocks in `blocks`: a failure counts up, and the `max_blocks`-th one in a
/// row releases instead (and resets the count); a green step resets it too.
pub fn decide(blocks: &mut u32, step: StopStep, max_blocks: u32) -> StopVerdict {
    match step {
        StopStep::AllGreen => {
            *blocks = 0;
            StopVerdict::Release
        }
        StopStep::Failed(m) => {
            *blocks += 1;
            if *blocks >= max_blocks.max(1) {
                *blocks = 0;
                StopVerdict::ForcedRelease(m)
            } else {
                StopVerdict::Block(m)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed() -> StopStep {
        StopStep::Failed(Message::new("x", "y", "z"))
    }

    #[test]
    fn blocks_count_up_to_a_forced_release_and_green_resets() {
        let mut blocks = 0;
        assert!(matches!(
            decide(&mut blocks, failed(), 3),
            StopVerdict::Block(_)
        ));
        assert!(matches!(
            decide(&mut blocks, failed(), 3),
            StopVerdict::Block(_)
        ));
        assert_eq!(blocks, 2);
        assert!(matches!(
            decide(&mut blocks, failed(), 3),
            StopVerdict::ForcedRelease(_)
        ));
        assert_eq!(blocks, 0);
        assert!(matches!(
            decide(&mut blocks, failed(), 3),
            StopVerdict::Block(_)
        ));
        assert_eq!(
            decide(&mut blocks, StopStep::AllGreen, 3),
            StopVerdict::Release
        );
        assert_eq!(blocks, 0);
        assert!(matches!(
            decide(&mut blocks, failed(), 3),
            StopVerdict::Block(_)
        ));
    }

    #[test]
    fn a_max_of_zero_or_one_never_blocks() {
        for max in [0, 1] {
            let mut blocks = 0;
            assert!(matches!(
                decide(&mut blocks, failed(), max),
                StopVerdict::ForcedRelease(_)
            ));
        }
    }
}
