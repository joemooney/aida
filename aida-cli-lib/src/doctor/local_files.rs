// trace:BUG-3113 | ai:claude
use crate::DoctorFinding;

pub(super) const CATEGORY: &str = "local-files";

pub(super) fn scan(root: &std::path::Path) -> Option<DoctorFinding> {
    Some(DoctorFinding {
        category: CATEGORY.into(),
        id: "primary-checkout".into(),
        summary: ".gitignore does not cover AIDA's local files".into(),
        action: crate::gitignore_entries::missing_advice(root)?,
        safe_heal: false,
    })
}
