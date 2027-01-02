use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileInfo {
    pub id: String,
    pub file_name: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub uploaded_by: String,
    pub uploaded_utc: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FileList {
    pub count: usize,
    pub files: Vec<FileInfo>,
}

pub fn valid_id(id: &str) -> bool {
    id.len() == 32 && uuid::Uuid::parse_str(id).is_ok()
}

pub fn valid_name(name: &str) -> bool {
    crate::file_transfer::safe_name(name)
}
