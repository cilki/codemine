//! Which models a provider's turns run on. The settings name a provider and,
//! optionally, a model for either tier; a tier left alone takes its best model
//! from `ranking.txt`, which this repository keeps up to date, matched against
//! what opencode and the proxy offer right now.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

/// The ranking, as maintained in the repository.
const RANKING: &str = include_str!("../ranking.txt");

/// What a line of the ranking says a model is for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tier {
    Greater,
    Lesser,
}

/// The two models a provider's turns can run on.
#[derive(Clone, PartialEq, Eq, Debug, Serialize)]
pub struct Models {
    /// The best model on offer, for turns that have to get things right.
    pub greater: String,
    /// The best cheap model on offer, for turns that only have to get done.
    pub lesser: String,
}

/// The models picked by hand in the settings, as `provider/model` IDs. None
/// follows the ranking, so a better release takes over once it is listed.
#[derive(Clone, Default, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Picks {
    pub greater: Option<String>,
    pub lesser: Option<String>,
}

#[cfg(test)]
impl Models {
    /// One model for both tiers, for the tests that need a config.
    pub fn test(model: &str) -> Models {
        Models {
            greater: model.into(),
            lesser: model.into(),
        }
    }
}

/// The ranking's `provider/model` IDs with their tiers, best first. A line
/// that isn't `id tier` is a mistake in the file, which a test catches.
fn ranking() -> impl Iterator<Item = (&'static str, Tier)> {
    RANKING
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| {
            let (id, tier) = line.split_once(char::is_whitespace)?;
            let tier = match tier.trim() {
                "greater" => Tier::Greater,
                "lesser" => Tier::Lesser,
                _ => return None,
            };
            Some((id, tier))
        })
}

/// `provider`'s ranked models out of those `offered`, best first.
fn on_offer(provider: &str, offered: &[String]) -> impl Iterator<Item = (&'static str, Tier)> {
    ranking().filter(move |(id, _)| {
        id.split_once('/').is_some_and(|(p, _)| p == provider)
            && offered.iter().any(|offer| offer == id)
    })
}

/// The models the settings can pick from for `provider`, best first.
pub fn choices(provider: &str, offered: &[String]) -> Vec<&'static str> {
    on_offer(provider, offered).map(|(id, _)| id).collect()
}

/// The models `provider`'s turns run on, out of those `offered` (the
/// `provider/model` IDs opencode can resolve and the proxy serves), leaving
/// out the ones opencode has `refused`. A pick that isn't among them (another
/// provider's, say) counts as no pick. Err says why there are none.
pub fn resolve(
    provider: &str,
    picks: &Picks,
    offered: &[String],
    refused: &BTreeSet<String>,
) -> Result<Models, String> {
    let usable: Vec<_> = on_offer(provider, offered)
        .filter(|(id, _)| !refused.contains(*id))
        .collect();
    let model = |tier, pick: &Option<String>| {
        usable
            .iter()
            .find(|(id, _)| pick.as_deref() == Some(*id))
            .or_else(|| usable.iter().find(|(_, of)| *of == tier))
            .map(|(id, _)| (*id).to_owned())
    };
    match (
        model(Tier::Greater, &picks.greater),
        model(Tier::Lesser, &picks.lesser),
    ) {
        (Some(greater), Some(lesser)) => Ok(Models { greater, lesser }),
        (Some(only), None) | (None, Some(only)) => Ok(Models {
            greater: only.clone(),
            lesser: only,
        }),
        (None, None) => Err(format!(
            "none of the {provider} models in ranking.txt is on offer{}",
            match refused.is_empty() {
                true => String::new(),
                false => format!(
                    " (opencode refused {})",
                    refused.iter().cloned().collect::<Vec<_>>().join(", ")
                ),
            }
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offered(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    /// Every line of the file says something, and only about a provider the
    /// settings can pick: a typo'd tier or provider would otherwise drop a
    /// model without a word.
    #[test]
    fn every_ranked_line_parses_and_names_a_routed_provider() {
        let lines = RANKING
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .count();
        assert_eq!(ranking().count(), lines);
        let providers = crate::proxy::providers();
        for provider in &providers {
            for tier in [Tier::Greater, Tier::Lesser] {
                assert!(
                    ranking().any(|(id, of)| of == tier && id.starts_with(&format!("{provider}/"))),
                    "{provider} has no {tier:?} model"
                );
            }
            // The settings' slider reads the lines as strongest to weakest.
            let tiers = ranking().filter(|(id, _)| id.starts_with(&format!("{provider}/")));
            assert!(
                tiers
                    .map(|(_, of)| of)
                    .is_sorted_by_key(|of| of == Tier::Lesser),
                "{provider} has a lesser model above a greater one"
            );
        }
        for (id, _) in ranking() {
            let (provider, model) = id.split_once('/').expect("a provider/model ID");
            assert!(providers.contains(&provider), "{id}");
            assert!(!model.is_empty(), "{id}");
        }
        let ids: Vec<&str> = ranking().map(|(id, _)| id).collect();
        let unique: BTreeSet<&str> = ids.iter().copied().collect();
        assert_eq!(ids.len(), unique.len(), "a model is ranked twice");
    }

    #[test]
    fn the_best_offered_model_of_each_tier_is_picked() {
        let models = resolve(
            "anthropic",
            &Picks::default(),
            &offered(&[
                "anthropic/claude-haiku-4-5-20251001",
                "anthropic/claude-opus-4-6",
                "anthropic/claude-opus-4-8",
                "anthropic/claude-sonnet-5",
                "anthropic/claude-unranked-9",
                "openai/gpt-5.6",
            ]),
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(
            models,
            Models {
                greater: "anthropic/claude-opus-4-8".into(),
                lesser: "anthropic/claude-sonnet-5".into(),
            }
        );
    }

    /// A provider with only one tier on offer still runs, on that tier's
    /// model, rather than not at all.
    #[test]
    fn a_missing_tier_borrows_the_other() {
        let only_lesser = resolve(
            "anthropic",
            &Picks::default(),
            &offered(&["anthropic/claude-haiku-5-5"]),
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(only_lesser.greater, "anthropic/claude-haiku-5-5");
        assert_eq!(only_lesser.lesser, "anthropic/claude-haiku-5-5");
        let only_greater = resolve(
            "openai",
            &Picks::default(),
            &offered(&["openai/gpt-5.5"]),
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(only_greater.lesser, "openai/gpt-5.5");
    }

    /// A model opencode refused is passed over for the next one down, and
    /// with nothing left the reason names it.
    #[test]
    fn a_refused_model_gives_way_to_the_next() {
        let on_offer = offered(&["anthropic/claude-opus-5-6", "anthropic/claude-opus-5"]);
        let refused: BTreeSet<String> = ["anthropic/claude-opus-5-6".to_owned()].into();
        let models = resolve("anthropic", &Picks::default(), &on_offer, &refused).unwrap();
        assert_eq!(models.greater, "anthropic/claude-opus-5");

        let err = resolve("anthropic", &Picks::default(), &on_offer[..1], &refused).unwrap_err();
        assert!(err.contains("anthropic/claude-opus-5-6"), "{err}");
        let err = resolve("google", &Picks::default(), &on_offer, &BTreeSet::new()).unwrap_err();
        assert!(err.contains("google"), "{err}");
    }

    /// A pick decides its own tier, whichever tier the ranking has the model
    /// in, and leaves the other to the ranking. One that can't run (not on
    /// offer, refused, another provider's) gives way to the ranking's.
    #[test]
    fn a_pick_overrides_the_ranking_while_it_can_run() {
        let on_offer = offered(&[
            "anthropic/claude-opus-5-6",
            "anthropic/claude-sonnet-5-6",
            "anthropic/claude-haiku-5-5",
            "openai/gpt-5.6",
        ]);
        assert_eq!(
            choices("anthropic", &on_offer),
            [
                "anthropic/claude-opus-5-6",
                "anthropic/claude-sonnet-5-6",
                "anthropic/claude-haiku-5-5",
            ]
        );
        let none = BTreeSet::new();
        let picks = Picks {
            greater: Some("anthropic/claude-sonnet-5-6".into()),
            lesser: None,
        };
        let models = resolve("anthropic", &picks, &on_offer, &none).unwrap();
        assert_eq!(models.greater, "anthropic/claude-sonnet-5-6");
        assert_eq!(models.lesser, "anthropic/claude-sonnet-5-6");

        let picks = Picks {
            greater: Some("openai/gpt-5.6".into()),
            lesser: Some("anthropic/claude-haiku-5-5".into()),
        };
        let models = resolve("anthropic", &picks, &on_offer, &none).unwrap();
        assert_eq!(models.greater, "anthropic/claude-opus-5-6");
        assert_eq!(models.lesser, "anthropic/claude-haiku-5-5");

        let refused = ["anthropic/claude-haiku-5-5".to_owned()].into();
        let models = resolve("anthropic", &picks, &on_offer, &refused).unwrap();
        assert_eq!(models.lesser, "anthropic/claude-sonnet-5-6");
        let models = resolve("anthropic", &picks, &on_offer[..2], &none).unwrap();
        assert_eq!(models.lesser, "anthropic/claude-sonnet-5-6");
    }
}
