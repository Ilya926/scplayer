use crate::{api::Api, model::Track};
use rand::seq::SliceRandom;
use std::collections::HashSet;

/// «Моя волна»: семена — недавние лайки, кандидаты — /related + немного знакомого из лайков.
/// Уже игравшее и заблокированные (часто скипаемые) исполнители отсеиваются.
pub fn build_batch(
    api: &Api,
    likes: &[Track],
    seen: &HashSet<u64>,
    blocked: &HashSet<String>,
) -> Vec<Track> {
    let mut rng = rand::thread_rng();
    let recent: Vec<&Track> = likes.iter().take(150).collect();
    let seeds: Vec<&&Track> = recent.choose_multiple(&mut rng, 4).collect();

    let mut ids: HashSet<u64> = HashSet::new();
    let mut cand: Vec<Track> = Vec::new();
    for s in seeds {
        if let Ok(list) = api.related(&s.urn()) {
            for t in list {
                if seen.contains(&t.id)
                    || blocked.contains(t.artist())
                    || t.streamable == Some(false)
                    || !ids.insert(t.id)
                {
                    continue;
                }
                cand.push(t);
            }
        }
    }
    cand.shuffle(&mut rng);
    cand.truncate(12);

    let mut familiar: Vec<Track> = likes
        .iter()
        .filter(|t| !seen.contains(&t.id) && !ids.contains(&t.id) && !blocked.contains(t.artist()))
        .cloned()
        .collect();
    familiar.shuffle(&mut rng);
    familiar.truncate(3);

    cand.extend(familiar);
    cand.shuffle(&mut rng);
    cand
}
