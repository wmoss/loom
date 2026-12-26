use std::path::Path as FsPath;
use weaver_api::operations::sessions as ops;
use weaver_api::{ChangeFileContentDto, ChangeSetDto, CommitsView};

use super::operations::{register, Bound, OperationContext};
use super::{require_session, ApiResult};

/// The `sessions.changes*` and `sessions.commits` operation bindings, folded
/// into the `sessions` bundle by [`super::sessions::bound_operations`].
pub(super) fn bound_operations() -> Vec<Bound> {
    vec![
        register::<ops::changes::Op, _, _>(op_changes),
        register::<ops::changes::content::Op, _, _>(op_changes_content),
        register::<ops::commits::Op, _, _>(op_commits),
    ]
}

async fn op_changes(
    context: OperationContext,
    input: ops::changes::Input,
) -> ApiResult<ChangeSetDto> {
    let (session, branch) = require_session(&context.state.db, &input.session).await?;
    Ok(crate::changes::load_scoped(
        FsPath::new(&session.work_dir),
        &branch.base_branch,
        &input.scope,
    )
    .await?)
}

async fn op_changes_content(
    context: OperationContext,
    input: ops::changes::content::Input,
) -> ApiResult<ChangeFileContentDto> {
    let (session, branch) = require_session(&context.state.db, &input.session).await?;
    Ok(crate::changes::load_content(
        FsPath::new(&session.work_dir),
        &branch.base_branch,
        &input.scope,
        &input.path_bytes,
        input.side,
        &input.mode,
    )
    .await?)
}

async fn op_commits(
    context: OperationContext,
    input: ops::commits::Input,
) -> ApiResult<CommitsView> {
    let (session, branch) = require_session(&context.state.db, &input.session).await?;
    Ok(crate::changes::commits(
        FsPath::new(&session.work_dir),
        &branch.base_branch,
        input.limit.unwrap_or(0),
    )
    .await?)
}
