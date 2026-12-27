//! Which models a provider's turns run on, and at what effort. The settings
//! name a provider and, optionally, a model and effort for either tier; a tier
//! left alone takes its best model from `ranking.txt`, which this repository
//! keeps up to date, matched against what opencode and the proxy offer right
//! now.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The ranking, as maintained in the repository.
const RANKING: &str = include_str!("../ranking.txt");

/// Every effort a model may have, lowest first, by opencode's names.
const EFFORTS: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// What a line of the ranking says a model is for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tier {
    Greater,
    Lesser,
}

/// A model and the effort it runs at, one stop of the settings' slider.
/// Written `provider/model effort`, or the bare ID for a model with no
/// efforts to pick from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Stop {
    /// The `provider/model` ID.
    pub model: &'static str,
    pub effort: Option<&'static str>,
}

impl Stop {
    /// The same model at the effort a task `requested`, or at the nearest it
    /// has: the highest one below, else its lowest. Without a request, or on
    /// a model with no efforts, the stop as it is.
    pub fn at(self, requested: Option<&str>) -> Stop {
        let level = |effort: &str| EFFORTS.iter().position(|known| *known == effort);
        let Some(requested) = requested.and_then(level) else {
            return self;
        };
        let Some(line) = ranking().find(|line| line.model == self.model) else {
            return self;
        };
        let stops = line.stops();
        stops
            .iter()
            .find(|stop| stop.effort.and_then(level) <= Some(requested))
            .or(stops.last())
            .copied()
            .unwrap_or(self)
    }
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(self.model)?;
        self.effort.map_or(Ok(()), |effort| write!(f, " {effort}"))
    }
}

impl Serialize for Stop {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// The two models a provider's turns can run on.
#[derive(Clone, PartialEq, Eq, Debug, Serialize)]
pub struct Models {
    /// The best model on offer, for turns that have to get things right.
    pub greater: Stop,
    /// The best cheap model on offer, for turns that only have to get done.
    pub lesser: Stop,
}

/// The stops picked by hand in the settings, as [`Stop`] writes them. None
/// follows the ranking, so a better release takes over once it is listed.
#[derive(Clone, Default, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Picks {
    #[serde(deserialize_with = "ranked_pick")]
    pub greater: Option<String>,
    #[serde(deserialize_with = "ranked_pick")]
    pub lesser: Option<String>,
}

/// A stored pick, with a ranked model named without an effort it has (picks
/// were bare model IDs once, and the ranking may drop an effort) moved to
/// that model's default stop.
fn ranked_pick<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    let pick = Option::<String>::deserialize(deserializer)?;
    Ok(pick.map(|pick| {
        let model = pick.split(' ').next().unwrap_or_default();
        match ranking().find(|line| line.model == model) {
            Some(line) if line.stops().iter().all(|stop| stop.to_string() != pick) => {
                line.default_stop().to_string()
            }
            _ => pick,
        }
    }))
}

/// Whether `effort` is one a task can ask for.
pub fn is_effort(effort: &str) -> bool {
    EFFORTS.contains(&effort)
}

#[cfg(test)]
impl Stop {
    /// A model with no efforts.
    pub fn test(model: &'static str) -> Stop {
        Stop {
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
            greater: Stop::test(model),
            lesser: Stop::test(model),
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
    /// The slider's stops for the model, highest effort first.
    fn stops(&self) -> Vec<Stop> {
        if self.efforts.is_empty() {
            return vec![self.default_stop()];
        }
        self.efforts
            .iter()
            .map(|effort| Stop {
                model: self.model,
                effort: Some(effort.trim_end_matches('*')),
            })
            .collect()
    }

    /// The model at its default effort.
    fn default_stop(&self) -> Stop {
        Stop {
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

/// The stops the settings can pick from for `provider`, best first.
pub fn choices(provider: &str, offered: &[String]) -> Vec<Stop> {
    on_offer(provider, offered)
        .flat_map(|line| line.stops())
        .collect()
}

/// The models `provider`'s turns run on and their efforts, out of those `offered` (the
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
        .filter(|line| !refused.contains(line.model))
        .collect();
    let model = |tier, pick: &Option<String>| {
        let picked = pick.as_ref().and_then(|pick| {
            let mut stops = usable.iter().flat_map(Ranked::stops);
            stops.find(|stop| stop.to_string() == *pick)
        });
        picked.or_else(|| {
            let best = usable.iter().find(|line| line.tier == tier)?;
            Some(best.default_stop())
        })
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

    /// A task's effort replaces the slider's, on whichever model the turn
    /// runs, as near as that model gets to it.
    #[test]
    fn a_requested_effort_replaces_the_stops_own() {
        let stop = |model| {
            let line = ranking().find(|line| line.model == model).unwrap();
            line.default_stop()
        };
        let opus = stop("anthropic/claude-opus-5-6");
        assert_eq!(opus.to_string(), "anthropic/claude-opus-5-6 medium");
        assert_eq!(opus.at(None), opus);
        assert_eq!(opus.at(Some("xhigh")).effort, Some("xhigh"));
        assert_eq!(opus.at(Some("low")).at(Some("medium")), opus);
        // Lower than any it has, and one between two it has.
        assert_eq!(opus.at(Some("none")).effort, Some("low"));
        let older = stop("anthropic/claude-opus-4-6");
        assert_eq!(older.at(Some("xhigh")), older);
        // A model with no efforts runs as it is.
        let haiku = stop("anthropic/claude-haiku-4-5-20251001");
        assert_eq!(haiku.at(Some("max")), haiku);
        assert_eq!(haiku.to_string(), haiku.model);
    }

    /// A pick stored before efforts existed is its model's default stop, as
    /// is one whose effort the ranking no longer has; anything else is kept.
    #[test]
    fn a_stored_pick_without_a_known_effort_gets_the_default() {
        let read = |pick: &str| {
            let picks: Picks =
                serde_json::from_value(serde_json::json!({ "greater": pick })).unwrap();
            assert_eq!(picks.lesser, None);
            picks.greater.unwrap()
        };
        let model = "anthropic/claude-opus-5-5";
        assert_eq!(read(model), format!("{model} medium"));
        assert_eq!(read(&format!("{model} gone")), format!("{model} medium"));
        assert_eq!(read(&format!("{model} low")), format!("{model} low"));
        assert_eq!(read("anthropic/unranked"), "anthropic/unranked");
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
        assert_eq!(models.greater.to_string(), "anthropic/claude-opus-4-8 high");
        assert_eq!(models.lesser.to_string(), "anthropic/claude-sonnet-5 high");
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
            choices("anthropic", &on_offer[1..])
                .iter()
                .map(Stop::to_string)
                .collect::<Vec<_>>(),
            [
                "anthropic/claude-sonnet-5-6 max",
                "anthropic/claude-sonnet-5-6 xhigh",
                "anthropic/claude-sonnet-5-6 high",
                "anthropic/claude-sonnet-5-6 medium",
                "anthropic/claude-sonnet-5-6 low",
                "anthropic/claude-haiku-5-5 max",
                "anthropic/claude-haiku-5-5 xhigh",
                "anthropic/claude-haiku-5-5 high",
                "anthropic/claude-haiku-5-5 medium",
                "anthropic/claude-haiku-5-5 low",
            ]
        );
        let none = BTreeSet::new();
        let picks = Picks {
            greater: Some("anthropic/claude-sonnet-5-6 max".into()),
            lesser: None,
        };
        let models = resolve("anthropic", &picks, &on_offer, &none).unwrap();
        assert_eq!(models.greater.effort, Some("max"));
        assert_eq!(models.greater.model, "anthropic/claude-sonnet-5-6");
        assert_eq!(
            models.lesser.to_string(),
            "anthropic/claude-sonnet-5-6 medium"
        );

        let picks = Picks {
            greater: Some("openai/gpt-5.6 high".into()),
            lesser: Some("anthropic/claude-haiku-5-5 low".into()),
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
