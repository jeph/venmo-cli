use super::{
    ActivityComment, ActivityCommentId, ActivityCommentRemovalApi, ActivityDetail,
    ActivityDetailApi, ActivityId,
};
use crate::features::activity::social::ActivitySocialMutationError;
use crate::features::payments::DefaultNoConfirmation;
use crate::features::payments::confirmation::{self, DefaultNoConfirmationError};
use crate::shared::{
    ApiOperationFailure, CredentialEnvelope, CredentialReader, require_credential,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActivityCommentRemovalPlan {
    activity: ActivityDetail,
    comment: ActivityComment,
}

impl ActivityCommentRemovalPlan {
    #[must_use]
    pub const fn activity(&self) -> &ActivityDetail {
        &self.activity
    }

    #[must_use]
    pub const fn comment(&self) -> &ActivityComment {
        &self.comment
    }
}

#[derive(Debug)]
pub struct PreparedActivityCommentRemoval {
    credential: CredentialEnvelope,
    plan: ActivityCommentRemovalPlan,
}

impl PreparedActivityCommentRemoval {
    #[must_use]
    pub const fn plan(&self) -> &ActivityCommentRemovalPlan {
        &self.plan
    }
}

#[derive(Debug)]
pub(crate) struct AuthorizedActivityCommentRemoval(PreparedActivityCommentRemoval);

#[derive(Debug, Eq, PartialEq)]
pub struct ActivityCommentRemovalResult {
    plan: ActivityCommentRemovalPlan,
    activity: ActivityDetail,
}

impl ActivityCommentRemovalResult {
    #[must_use]
    pub const fn plan(&self) -> &ActivityCommentRemovalPlan {
        &self.plan
    }

    /// The parent activity re-read after the removal, which no longer contains the comment.
    #[must_use]
    pub const fn activity(&self) -> &ActivityDetail {
        &self.activity
    }
}

/// Reads the parent activity and finds the comment in it, so a dry run reports a comment that
/// does not exist instead of only the IDs it was given.
pub async fn prepare<R, A>(
    credentials: &R,
    api: &A,
    activity_id: &ActivityId,
    comment_id: &ActivityCommentId,
) -> Result<PreparedActivityCommentRemoval, ActivitySocialMutationError>
where
    R: CredentialReader,
    A: ActivityDetailApi,
{
    let credential = require_credential(credentials)?.envelope;
    let activity = api
        .activity_by_id(
            credential.access_token(),
            credential.device_id(),
            credential.user_id(),
            activity_id,
        )
        .await
        .map_err(|source| ActivitySocialMutationError::Preflight {
            source: ApiOperationFailure::new(source),
        })?;
    if activity.id() != activity_id {
        return Err(ActivitySocialMutationError::ResponseContract {
            problem: "the preflight returned a different activity ID",
        });
    }
    let comments =
        activity
            .social()
            .comments()
            .ok_or(ActivitySocialMutationError::ResponseContract {
                problem: "the preflight omitted the activity's comments",
            })?;
    let comment = match comments
        .items()
        .iter()
        .find(|comment| comment.id() == comment_id)
    {
        Some(comment) => comment.clone(),
        None if comments.is_complete() => return Err(ActivitySocialMutationError::CommentNotFound),
        None => return Err(ActivitySocialMutationError::CommentsIncomplete),
    };
    Ok(PreparedActivityCommentRemoval {
        credential,
        plan: ActivityCommentRemovalPlan { activity, comment },
    })
}

pub(crate) fn authorize<P>(
    prompt: &P,
    prepared: PreparedActivityCommentRemoval,
    assume_yes: bool,
) -> Result<AuthorizedActivityCommentRemoval, ActivitySocialMutationError>
where
    P: DefaultNoConfirmation,
{
    confirmation::authorize(prompt, assume_yes, "Remove this comment?").map_err(
        |error| match error {
            DefaultNoConfirmationError::Required => {
                ActivitySocialMutationError::ConfirmationRequired
            }
            DefaultNoConfirmationError::Declined => {
                ActivitySocialMutationError::ConfirmationDeclined
            }
            DefaultNoConfirmationError::Prompt(source) => {
                ActivitySocialMutationError::Confirmation { source }
            }
        },
    )?;
    Ok(AuthorizedActivityCommentRemoval(prepared))
}

pub(crate) async fn execute<A>(
    api: &A,
    authorized: AuthorizedActivityCommentRemoval,
) -> Result<ActivityCommentRemovalResult, ActivitySocialMutationError>
where
    A: ActivityCommentRemovalApi,
{
    let AuthorizedActivityCommentRemoval(prepared) = authorized;
    let credential = &prepared.credential;
    let activity_id = prepared.plan.activity.id();
    let updated = api
        .remove_activity_comment(
            credential.access_token(),
            credential.device_id(),
            credential.user_id(),
            activity_id,
            prepared.plan.comment.id(),
        )
        .await
        .map_err(|source| ActivitySocialMutationError::Mutation {
            source: ApiOperationFailure::new(source),
        })?;
    if updated.id() != activity_id {
        return Err(ActivitySocialMutationError::OutcomeUnknown {
            problem: "the reconciled response identified a different activity",
        });
    }
    Ok(ActivityCommentRemovalResult {
        plan: prepared.plan,
        activity: updated,
    })
}
