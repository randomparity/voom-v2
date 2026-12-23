use std::io;

use voom_control_plane::file::ExplainSubject;
use voom_core::{StorageRootId, TicketId};

use crate::cli::FileCommand;
use crate::commands::common::{emit_voom_error, open_control_plane};
use crate::envelope::{Local, emit_ok};

const COMMAND: &str = "file";

pub async fn run(database_url: &str, local: Local, command: FileCommand) -> io::Result<i32> {
    let FileCommand::Explain { path, record, root } = command;
    let subject = match (path, record) {
        (_, Some(record)) => ExplainSubject::Record(TicketId(record)),
        (Some(path), None) => ExplainSubject::Path {
            path: std::path::absolute(path)?.to_string_lossy().into_owned(),
            root: root.map(StorageRootId),
        },
        (None, None) => unreachable!("clap requires a path or --record"),
    };
    let cp = match open_control_plane(COMMAND, database_url, &local).await? {
        Ok(cp) => cp,
        Err(code) => return Ok(code),
    };
    match cp.explain_file(&subject).await {
        Ok(explanation) => emit_ok(COMMAND, explanation, Some(local), Vec::new()).map(|()| 0),
        Err(err) => emit_voom_error(COMMAND, &err, local),
    }
}
