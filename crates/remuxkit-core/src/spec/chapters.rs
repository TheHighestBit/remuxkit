/// What a job's output holds of chapters
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChapterPlan {
    /// The input's, as they are
    #[default]
    Keep,
    Drop,
}
