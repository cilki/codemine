//! Which models a provider's turns run on, and at what effort. The settings
//! name a provider and, optionally, a model for either tier and the range of
//! efforts turns stay within; a tier left alone takes its best model from
//! `ranking.txt`, which this repository keeps up to date, matched against what
//! opencode and the proxy offer right now.

use std::collections::BTreeSet;
use std::fmt;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

/// The ranking, as maintained in the repository.
const RANKING: &str = include_str!("../ranking.txt");

/// Every effort a model may have, lowest first, by opencode's names.
pub const EFFORTS: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// What a line of the ranking says a model is for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tier {
    Greater,
    Lesser,
}

/// Where `effort` comes in [`EFFORTS`].
fn level(effort: &str) -> Option<usize> {
    EFFORTS.iter().position(|known| *known == effort)
}

/// The efforts turns may run at, as the settings' slider bounds them. A side
/// left None has no bound.
#[derive(Clone, Default, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Efforts {
    pub lowest: Option<String>,
    pub highest: Option<String>,
}

impl Efforts {
    /// Both ends as levels.
    fn bounds(&self) -> (usize, usize) {
        let bound = |effort: &Option<String>| effort.as_deref().and_then(level);
        (
            bound(&self.lowest).unwrap_or(0),
            bound(&self.highest).unwrap_or(EFFORTS.len() - 1),
        )
    }

    pub fn validate(&self) -> Result<()> {
        for effort in [&self.lowest, &self.highest].into_iter().flatten() {
            if !is_effort(effort) {
                bail!("there is no effort \"{effort}\"");
            }
        }
        let (lowest, highest) = self.bounds();
        if lowest > highest {
            bail!("the lowest effort is above the highest");
        }
        Ok(())
    }
}

/// A model and the effort it runs at.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ModelEffort {
    /// The `provider/model` ID.
    pub model: &'static str,
    /// None for a model with no efforts to pick from.
    pub effort: Option<&'static str>,
}

impl ModelEffort {
    /// The same model at the effort a task `requested`, or without a request
    /// at its own, kept within `range`. A model that lacks that effort runs at
    /// the nearest below it that is in the range, else at its lowest in the
    /// range. One with none in the range runs at the nearest below the range,
    /// else at its lowest.
    pub fn at(self, requested: Option<&str>, range: &Efforts) -> ModelEffort {
        let Some(wanted) = requested.or(self.effort).and_then(level) else {
            return self;
        };
        let Some(line) = ranking().find(|line| line.model == self.model) else {
            return self;
        };
        let (lowest, highest) = range.bounds();
        let wanted = wanted.max(lowest).min(highest);
        let mut efforts: Vec<_> = line
            .efforts()
            .filter_map(|effort| Some((level(effort)?, effort)))
            .collect();
        let allowed = |(at, _): &(usize, _)| (lowest..=highest).contains(at);
        if efforts.iter().any(allowed) {
            efforts.retain(allowed);
        }
        let nearest = efforts.iter().find(|(at, _)| *at <= wanted);
        ModelEffort {
            effort: nearest.or(efforts.last()).map(|(_, effort)| *effort),
            ..self
        }
    }
}

impl fmt::Display for ModelEffort {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(self.model)?;
        self.effort
            .map_or(Ok(()), |effort| write!(f, " at {effort} effort"))
    }
}

/// The two models a provider's turns can run on.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Models {
    /// The best model on offer, for turns that have to get things right.
    pub greater: ModelEffort,
    /// The best cheap model on offer, for turns that only have to get done.
    pub lesser: ModelEffort,
}

impl Models {
    /// The same models, their efforts kept within `range`.
    pub fn within(&self, range: &Efforts) -> Models {
        Models {
            greater: self.greater.at(None, range),
            lesser: self.lesser.at(None, range),
        }
    }
}

/// The models picked by hand in the settings, as `provider/model` IDs. None
/// follows the ranking, so a better release takes over once it is listed.
#[derive(Clone, Default, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Picks {
    pub greater: Option<String>,
    pub lesser: Option<String>,
}

/// Whether `effort` is one a task can ask for.
pub fn is_effort(effort: &str) -> bool {
    level(effort).is_some()
}

#[cfg(test)]
impl ModelEffort {
    /// A model with no efforts.
    pub fn test(model: &'static str) -> ModelEffort {
        ModelEffort {
            model,
            effort: None,
        }
    }
}

#[cfg(test)]
impl Models {
    /// One model for both tiers, for the tests that need a config.
    pub fn test(model: &'static str) -> Models {
        Models {
            greater: ModelEffort::test(model),
            lesser: ModelEffort::test(model),
        }
    }
}

/// One line of the ranking.
struct Ranked {
    /// The `provider/model` ID.
    model: &'static str,
    tier: Tier,
    /// The model's efforts as the line has them: highest first, the default
    /// marked `*`.
    efforts: Vec<&'static str>,
}

impl Ranked {
    /// The model's efforts, highest first.
    fn efforts(&self) -> impl Iterator<Item = &'static str> {
        self.efforts.iter().map(|e| e.trim_end_matches('*'))
    }

    /// The model at its default effort.
    fn at_default(&self) -> ModelEffort {
        ModelEffort {
            model: self.model,
            effort: self.efforts.iter().find_map(|e| e.strip_suffix('*')),
        }
    }
}

/// The ranking's lines, best first. One that isn't `id tier effort...` is a
/// mistake in the file, which a test catches.
fn ranking() -> impl Iterator<Item = Ranked> {
    RANKING
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            Some(Ranked {
                model: words.next()?,
                tier: match words.next()? {
                    "greater" => Tier::Greater,
                    "lesser" => Tier::Lesser,
                    _ => return None,
                },
                efforts: words.collect(),
            })
        })
}

/// `provider`'s ranked models out of those `offered`, best first.
fn on_offer(provider: &str, offered: &[String]) -> impl Iterator<Item = Ranked> {
    ranking().filter(move |line| {
        line.model
            .split_once('/')
            .is_some_and(|(p, _)| p == provider)
            && offered.iter().any(|offer| offer == line.model)
    })
}

/// The models the settings can pick from for `provider`, best first.
pub fn choices(provider: &str, offered: &[String]) -> Vec<&'static str> {
    on_offer(provider, offered).map(|line| line.model).collect()
}

/// The efforts any of those models has, lowest first.
pub fn efforts(provider: &str, offered: &[String]) -> Vec<&'static str> {
    let had: BTreeSet<_> = on_offer(provider, offered)
        .flat_map(|line| line.efforts().collect::<Vec<_>>())
        .collect();
    EFFORTS.into_iter().filter(|e| had.contains(e)).collect()
}

/// The models `provider`'s turns run on, out of those `offered` (the
/// `provider/model` IDs opencode can resolve and the proxy serves), leaving
/// out the ones opencode has `refused`, each at its default effort. A pick
/// that isn't among them (another provider's, say) counts as no pick. Err says
/// why there are none.
pub fn resolve(
    provider: &str,
    picks: &Picks,
    offered: &[String],
    refused: &BTreeSet<String>,
) -> Result<Models, String> {
    let usable: Vec<_> = on_offer(provider, offered)
        .filter(|line| !refused.contains(line.model))
        .collect();
    let model = |tier, pick: &Option<String>| {
        usable
            .iter()
            .find(|line| pick.as_deref() == Some(line.model))
            .or_else(|| usable.iter().find(|line| line.tier == tier))
            .map(Ranked::at_default)
    };
    match (
        model(Tier::Greater, &picks.greater),
        model(Tier::Lesser, &picks.lesser),
    ) {
        (Some(greater), Some(lesser)) => Ok(Models { greater, lesser }),
        (Some(only), None) | (None, Some(only)) => Ok(Models {
            greater: only,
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
    /// settings can pick: a typo'd tier, provider or effort would otherwise
    /// drop a model, or fail its turns, without a word.
    #[test]
    fn every_ranked_line_parses_and_names_a_routed_provider() {
        let lines = RANKING
            .lines()
            .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
            .count();
        assert_eq!(ranking().count(), lines);
        let providers = crate::proxy::providers();
        for provider in &providers {
            let of_provider = || {
                let prefix = format!("{provider}/");
                ranking().filter(move |line| line.model.starts_with(&prefix))
            };
            for tier in [Tier::Greater, Tier::Lesser] {
                assert!(
                    of_provider().any(|line| line.tier == tier),
                    "{provider} has no {tier:?} model"
                );
            }
            // The settings' slider reads the lines as strongest to weakest.
            assert!(
                of_provider().is_sorted_by_key(|line| line.tier == Tier::Lesser),
                "{provider} has a lesser model above a greater one"
            );
        }
        for Ranked { model, efforts, .. } in ranking() {
            let (provider, name) = model.split_once('/').expect("a provider/model ID");
            assert!(providers.contains(&provider), "{model}");
            assert!(!name.is_empty(), "{model}");
            let levels: Vec<usize> = efforts
                .iter()
                .map(|effort| {
                    let effort = effort.trim_end_matches('*');
                    let level = EFFORTS.iter().position(|known| *known == effort);
                    level.unwrap_or_else(|| panic!("{model} has no such effort as {effort}"))
                })
                .collect();
            assert!(
                levels.is_sorted_by(|a, b| a > b),
                "{model}'s efforts aren't highest first"
            );
            let defaults = efforts.iter().filter(|e| e.ends_with('*')).count();
            assert_eq!(defaults, usize::from(!efforts.is_empty()), "{model}");
        }
        let models: Vec<&str> = ranking().map(|line| line.model).collect();
        let unique: BTreeSet<&str> = models.iter().copied().collect();
        assert_eq!(models.len(), unique.len(), "a model is ranked twice");
    }

    fn range(lowest: &str, highest: &str) -> Efforts {
        Efforts {
            lowest: Some(lowest.into()),
            highest: Some(highest.into()),
        }
    }

    fn at_default(model: &str) -> ModelEffort {
        let line = ranking().find(|line| line.model == model).unwrap();
        line.at_default()
    }

    /// A task's effort replaces the model's default, on whichever model the
    /// turn runs, as near as that model gets to it.
    #[test]
    fn a_requested_effort_replaces_the_default() {
        let any = Efforts::default();
        let opus = at_default("anthropic/claude-opus-5-6");
        assert_eq!(opus.effort, Some("medium"));
        assert_eq!(opus.at(None, &any), opus);
        assert_eq!(opus.at(Some("xhigh"), &any).effort, Some("xhigh"));
        // Lower than any it has, and one between two it has.
        assert_eq!(opus.at(Some("none"), &any).effort, Some("low"));
        let older = at_default("anthropic/claude-opus-4-6");
        assert_eq!(older.at(Some("xhigh"), &any).effort, Some("high"));
        // A model with no efforts runs as it is.
        let haiku = at_default("anthropic/claude-haiku-4-5-20251001");
        assert_eq!(haiku.at(Some("max"), &range("low", "high")), haiku);
        assert_eq!(haiku.to_string(), haiku.model);
    }

    /// The range holds for a task's effort and a model's default alike.
    #[test]
    fn efforts_stay_within_the_range() {
        let opus = at_default("anthropic/claude-opus-5-6");
        let effort = |requested, range| opus.at(requested, &range).effort;
        assert_eq!(effort(None, range("low", "max")), Some("medium"));
        assert_eq!(effort(None, range("high", "max")), Some("high"));
        assert_eq!(effort(None, range("low", "low")), Some("low"));
        assert_eq!(effort(Some("xhigh"), range("low", "high")), Some("high"));
        assert_eq!(effort(Some("low"), range("medium", "max")), Some("medium"));
        let from_high = Efforts {
            highest: None,
            ..range("high", "max")
        };
        assert_eq!(effort(None, from_high.clone()), Some("high"));
        assert_eq!(effort(Some("max"), from_high), Some("max"));

        // No xhigh on this one: the range's max is nearer than leaving it, and
        // with nothing in the range it runs just below.
        let older = at_default("anthropic/claude-opus-4-6");
        assert_eq!(older.at(None, &range("xhigh", "max")).effort, Some("max"));
        assert_eq!(
            older.at(Some("low"), &range("xhigh", "xhigh")).effort,
            Some("high")
        );
        assert_eq!(
            older.at(None, &range("none", "minimal")).effort,
            Some("low")
        );
    }

    #[test]
    fn a_range_names_known_efforts_in_order() {
        assert!(Efforts::default().validate().is_ok());
        assert!(range("low", "low").validate().is_ok());
        assert!(range("high", "low").validate().is_err());
        assert!(range("low", "hihg").validate().is_err());
    }

    /// The effort slider's stops are what the offered models have between
    /// them, lowest first.
    #[test]
    fn a_provider_offers_every_effort_its_models_have() {
        let on_offer = offered(&[
            "google/gemini-3.1-pro-preview",
            "google/gemini-3.6-flash",
            "openai/gpt-5.6",
            "anthropic/claude-haiku-4-5-20251001",
        ]);
        let google = efforts("google", &on_offer);
        assert_eq!(google, ["minimal", "low", "medium", "high"]);
        assert!(efforts("anthropic", &on_offer).is_empty());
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
            models.greater.to_string(),
            "anthropic/claude-opus-4-8 at high effort"
        );
        assert_eq!(models.lesser.model, "anthropic/claude-sonnet-5");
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
        assert_eq!(only_lesser.greater.model, "anthropic/claude-haiku-5-5");
        assert_eq!(only_lesser.lesser.model, "anthropic/claude-haiku-5-5");
        let only_greater = resolve(
            "openai",
            &Picks::default(),
            &offered(&["openai/gpt-5.5"]),
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(only_greater.lesser.model, "openai/gpt-5.5");
    }

    /// A model opencode refused is passed over for the next one down, and
    /// with nothing left the reason names it.
    #[test]
    fn a_refused_model_gives_way_to_the_next() {
        let on_offer = offered(&["anthropic/claude-opus-5-6", "anthropic/claude-opus-5"]);
        let refused: BTreeSet<String> = ["anthropic/claude-opus-5-6".to_owned()].into();
        let models = resolve("anthropic", &Picks::default(), &on_offer, &refused).unwrap();
        assert_eq!(models.greater.model, "anthropic/claude-opus-5");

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
        assert_eq!(models.greater.model, "anthropic/claude-sonnet-5-6");
        assert_eq!(models.lesser.model, "anthropic/claude-sonnet-5-6");

        let picks = Picks {
            greater: Some("openai/gpt-5.6".into()),
            lesser: Some("anthropic/claude-haiku-5-5".into()),
        };
        let models = resolve("anthropic", &picks, &on_offer, &none).unwrap();
        assert_eq!(models.greater.model, "anthropic/claude-opus-5-6");
        assert_eq!(models.lesser.model, "anthropic/claude-haiku-5-5");

        let refused = ["anthropic/claude-haiku-5-5".to_owned()].into();
        let models = resolve("anthropic", &picks, &on_offer, &refused).unwrap();
        assert_eq!(models.lesser.model, "anthropic/claude-sonnet-5-6");
        let models = resolve("anthropic", &picks, &on_offer[..2], &none).unwrap();
        assert_eq!(models.lesser.model, "anthropic/claude-sonnet-5-6");
    }
}
