use std::sync::Arc;

use crate::profile::{Profile, Thinking};
use nanocode_backend_antigravity_client::{
    BodyFacts, Content, ContentsBody, Json, Route, Trajectory,
};

pub struct Ids {
    pub cascade: String,
    pub trajectory: String,
}

pub struct Prefix {
    pub system: Json,
    pub tools: Json,
}

impl Prefix {
    pub fn new(system: &str, declarations: &[String]) -> Self {
        Self {
            system: Json::object([
                ("role", Json::str("user")),
                (
                    "parts",
                    Json::Array(vec![Json::object([("text", Json::str(system))])]),
                ),
            ]),
            tools: Json::Array(
                declarations
                    .iter()
                    .map(|declaration| {
                        Json::object([(
                            "functionDeclarations",
                            Json::Array(vec![Json::Raw(declaration.clone())]),
                        )])
                    })
                    .collect(),
            ),
        }
    }
}

pub struct Request<'a> {
    pub contents: &'a Arc<Vec<Content>>,
    pub extra: Option<&'a Content>,
    pub prefix: &'a Prefix,
    pub profile: &'a Profile,
    pub ids: &'a Ids,
    pub step: u64,
    pub call: u64,
    pub max_output_tokens: u32,
    pub execution: Option<&'a str>,
    pub labels: LabelsMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LabelsMode {
    None,
    Full,
    VertexConversation,
}

impl LabelsMode {
    pub const fn for_route(route: &Route) -> Self {
        match route {
            Route::Vertex { .. } => Self::VertexConversation,
            Route::VertexExpress => Self::None,
            Route::Gateway | Route::GeminiApi | Route::Antigravity { .. } | Route::GoogleAiPlan => {
                Self::Full
            }
        }
    }
}

fn vertex_label_value(raw: &str) -> String {
    raw.chars()
        .map(|ch| {
            let lower = ch.to_ascii_lowercase();
            if lower.is_ascii_lowercase() || lower.is_ascii_digit() || lower == '-' || lower == '_'
            {
                lower
            } else {
                '-'
            }
        })
        .take(63)
        .collect()
}

impl Request<'_> {
    pub fn body(&self) -> ContentsBody {
        ContentsBody::new(Arc::clone(self.contents), self.extra.cloned(), self.tail())
    }

    pub fn facts(&self) -> BodyFacts {
        BodyFacts {
            thinking_level: matches!(self.profile.thinking, Thinking::Level(_)),
            trajectory: Some(Trajectory {
                cascade: self.ids.cascade.clone(),
                id: self.ids.trajectory.clone(),
                step: self.step,
            }),
        }
    }

    fn tail(&self) -> String {
        let mut out = String::from("]");
        out.push_str(", \"systemInstruction\":");
        self.prefix.system.write(&mut out);
        out.push_str(", \"tools\":");
        self.prefix.tools.write(&mut out);
        if let Some(labels) = self.labels() {
            out.push_str(", \"labels\":");
            labels.write(&mut out);
        }
        out.push_str(", \"generationConfig\":");
        self.profile
            .generation(self.max_output_tokens)
            .write(&mut out);
        out.push('}');
        out
    }

    fn labels(&self) -> Option<Json> {
        let flag = |value: bool| Json::str(if value { "true" } else { "false" });
        match self.labels {
            LabelsMode::None => None,
            LabelsMode::VertexConversation => {
                if crate::sim::mutated(crate::sim::Mutation::VertexConversationLabelOmitted)
                    || self.ids.cascade.is_empty()
                {
                    return None;
                }
                let sanitized = vertex_label_value(&self.ids.cascade);
                if sanitized.is_empty() {
                    return None;
                }
                Some(Json::Object(vec![(
                    "conversation_id".to_owned(),
                    Json::str(sanitized),
                )]))
            }
            LabelsMode::Full => {
                let trajectory_source = (!crate::sim::mutated(
                    crate::sim::Mutation::GatewayTrajectorySourceOmitted,
                ))
                .then_some((
                    "trajectory_source",
                    Json::str("CORTEX_TRAJECTORY_SOURCE_CLI"),
                ));
                Some(Json::Object(
                    [
                        ("cascade_id", Json::str(self.ids.cascade.clone())),
                        ("client", Json::str("antigravity-cli")),
                        (
                            "goog-originating-logical-product-id",
                            Json::str("48c6cd67-05ce-4112-a170-ad8e0c7c136c"),
                        ),
                        ("goog-originating-service-id", Json::str("a153-a454-6272")),
                    ]
                    .into_iter()
                    .chain(
                        self.execution
                            .map(|execution| ("last_execution_id", Json::str(execution))),
                    )
                    .chain([
                        ("last_step_index", Json::str(self.step.to_string())),
                        ("model_enum", Json::str(self.profile.model_enum)),
                        (
                            "request_id",
                            Json::str(format!("{}-{}", self.ids.trajectory, self.call)),
                        ),
                        ("root_cascade_id", Json::str(self.ids.cascade.clone())),
                        ("trajectory_id", Json::str(self.ids.trajectory.clone())),
                    ])
                    .chain(trajectory_source)
                    .chain([
                        ("used_claude", flag(false)),
                        ("used_claude_conservative", flag(false)),
                        ("used_non_gemini_model", flag(!self.profile.gemini)),
                    ])
                    .map(|(key, value)| (key.to_owned(), value))
                    .collect(),
                ))
            }
        }
    }
}
