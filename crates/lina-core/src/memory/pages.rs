//! Memory page index sync (lina#1032): keeps `memory.index` converged with the forge brain head.

mod page;

use tokio_postgres::types::Json;

use crate::forge::{BRAIN, Forge, ForgeError};
use crate::store::{Store, StoreError};

macro_rules! area_records {
    ($area:literal) => {
        concat!("(SELECT p.path, l.line_id, l.text FROM memory.pages p
            JOIN memory.lines l ON l.page_slug = p.slug AND l.agent_id = '*' AND l.in_file
                AND l.grade = 'owner' AND l.state = 'current'
            WHERE p.path = 'areas/area-' || encode(sha256(convert_to(", $area, ", 'UTF8')), 'hex') || '.md'
                AND p.agent_id = '*' AND p.type = 'concept' AND p.title = normalize(", $area, ", NFC)
                AND EXISTS (SELECT FROM memory.line_sources s WHERE s.line_id = l.line_id AND s.agent_id = '*'))")
    };
}
pub(crate) use area_records;

const MARK: &str = "SELECT mark FROM memory.refine_marks WHERE refiner = 'index' AND subject = '*'";

#[derive(Debug, thiserror::Error)]
pub enum IndexError {
    #[error("the brain repository")]
    Forge(#[from] ForgeError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

pub async fn sync(store: &Store, forge: &impl Forge) -> Result<(), IndexError> {
    let Some(head) = forge.head(BRAIN).await? else {
        return Ok(());
    };
    let mark = store
        .shared(async |tx| {
            Ok(tx
                .query_opt(MARK, &[])
                .await?
                .map(|r| r.get::<_, String>(0)))
        })
        .await?;
    if mark.as_deref() == Some(head.as_str()) {
        return Ok(());
    }
    let pages = page::pages(forge.files(BRAIN, &head, ".md").await?);
    store
        .shared(async |tx| {
            tx.execute("SELECT memory.index($1, $2)", &[&head, &Json(&pages)])
                .await?;
            Ok(())
        })
        .await?;
    Ok(())
}
