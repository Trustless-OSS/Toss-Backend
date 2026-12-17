use crate::{
    error::{map_db_err, require_db},
    shared::models::schema,
};
use rust_decimal::Decimal;
use tracing::{info, warn};
use uuid::Uuid;

use crate::{
    error::AppError,
    modules::{
        bounty::repository::{
            get_assignment_for_issue, get_bounty_with_repo, update_assignment_payout_status,
            update_bounty_status,
        },
        escrow::trustless_work::escrow_service::TrustlessWorkAPI,
        github::{
            auth::{
                fetch_github_pull_request, post_comment, post_maintainer_comment, GitHubPullRequest,
            },
            comments,
            handlers::helpers::{
                dispute_milestone, explorer_tx_url, extract_issue_numbers,
                resolve_milestone_dispute,
            },
        },
        notification::{
            kinds::{Kind, Notify},
            service::Service,
        },
    },
    shared::models::{Bounty, Profile, Repo, Wallet},
    state::AppState,
};

#[derive(Debug, Clone)]
pub struct IssueContext {
    pub issue: Bounty,
    pub repo: Repo,
    pub assignee: Option<Profile>,
    pub wallet: Option<Wallet>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    WaitForWallet {
        github_username: String,
    },
    PushMilestone {
        payout_address: String,
        payout_chain: String,
    },
    ReleasePayout {
        milestone_index: i32,
        escrow_amount: Decimal,
    },
    RepairDatabase {
        milestone_index: i32,
    },
    Settled,
    Waiting {
        reason: String,
    },
    Blocked {
        reason: String,
    },
}

impl Decision {
    pub fn label(&self) -> &'static str {
        match self {
            Self::WaitForWallet { .. } => "wait-for-wallet",
            Self::PushMilestone { .. } => "push-milestone",
            Self::ReleasePayout { .. } => "release-payout",
            Self::RepairDatabase { .. } => "repair-database",
            Self::Settled => "settled",
            Self::Waiting { .. } => "waiting",
            Self::Blocked { .. } => "blocked",
        }
    }

    pub fn park_reason(&self) -> Option<String> {
        match self {
            Self::WaitForWallet { .. } => Some("waiting for a payout wallet".to_string()),
            Self::Waiting { reason } => Some(reason.clone()),
            _ => None,
        }
    }

    pub fn wants_recheck(&self) -> bool {
        self.park_reason().is_some()
    }
}

pub async fn load_context(
    state: &AppState,
    bounty_id: Uuid,
) -> Result<Option<IssueContext>, AppError> {
    let Some((bounty, repo)) = get_bounty_with_repo(state, bounty_id).await? else {
        return Ok(None);
    };

    let (assignee, wallet) = match get_assignment_for_issue(state, bounty.id).await? {
        Some((b, profile)) => {
            let wallet = if let Some(ref p) = profile {
                get_primary_wallet(state, p.id).await?
            } else {
                None
            };
            let _ = b;
            (profile, wallet)
        }
        None => (None, None),
    };

    Ok(Some(IssueContext {
        issue: bounty,
        repo,
        assignee,
        wallet,
    }))
}

pub async fn escrow_reward_amount(
    state: &AppState,
    repo: &Repo,
    issue: &Bounty,
) -> Result<Decimal, AppError> {
    let Some(milestone_index) = issue.milestone_index else {
        return issue
            .reward_amount
            .ok_or_else(|| AppError::bad_request("Bounty reward amount is unavailable"));
    };
    let contract_id = repo
        .escrow_contract_id
        .as_deref()
        .ok_or_else(|| AppError::bad_request("No escrow deployed"))?;
    TrustlessWorkAPI::new(state.clone())
        .fetch_milestone_state(contract_id, milestone_index)
        .await?
        .and_then(|milestone| milestone.amount)
        .ok_or_else(|| AppError::bad_request("Escrow milestone amount is unavailable"))
}

async fn get_primary_wallet(
    state: &AppState,
    profile_id: Uuid,
) -> Result<Option<Wallet>, AppError> {
    let mut db = require_db(&state.db)?;
    let mut wallets = schema::Wallet::filter_by_profile_id(profile_id)
        .exec(&mut db)
        .await
        .map_err(map_db_err)?;

    wallets.sort_by_key(|wallet| (wallet.chain != "stellar", !wallet.is_primary));
    Ok(wallets
        .into_iter()
        .find(|wallet| wallet.chain == "stellar" || wallet.is_primary)
        .map(Wallet::from))
}

pub async fn get_maintainer_payout_wallet(
    state: &AppState,
    repo_id: Uuid,
    exclude_profile_id: Uuid,
) -> Result<Option<String>, AppError> {
    use crate::{
        error::{map_db_err, require_db},
        shared::models::schema,
    };

    let mut db = require_db(&state.db)?;
    let mut maintainers = schema::RepoMaintainer::filter_by_repo_id(repo_id)
        .exec(&mut db)
        .await
        .map_err(map_db_err)?;
    maintainers.sort_by_key(|maintainer| (maintainer.role != "owner", maintainer.profile_id));

    let mut contributor_wallet = None;
    for maintainer in maintainers {
        let wallets = schema::Wallet::filter_by_profile_id(maintainer.profile_id)
            .exec(&mut db)
            .await
            .map_err(map_db_err)?;
        if let Some(wallet) = wallets
            .iter()
            .find(|wallet| wallet.chain == "stellar" && wallet.is_primary)
            .or_else(|| wallets.iter().find(|wallet| wallet.chain == "stellar"))
        {
            if maintainer.profile_id == exclude_profile_id {
                contributor_wallet.get_or_insert_with(|| wallet.address.clone());
                continue;
            }
            return Ok(Some(wallet.address.clone()));
        }
    }

    Ok(contributor_wallet)
}

pub async fn evaluate(state: &AppState, ctx: &IssueContext) -> Result<Decision, AppError> {
    let IssueContext {
        issue,
        repo,
        assignee,
        wallet,
    } = ctx;

    if issue.status == "cancelled" || issue.status == "paid" {
        return Ok(Decision::Settled);
    }

    let Some(assignee) = assignee.as_ref() else {
        return Ok(Decision::Waiting {
            reason: "bounty has no assignee yet".to_string(),
        });
    };

    if issue.reward_amount.unwrap_or(Decimal::ZERO) <= Decimal::ZERO {
        return Ok(Decision::Waiting {
            reason: "bounty reward amount has not been configured yet".to_string(),
        });
    }

    let Some(contract_id) = repo.escrow_contract_id.as_deref() else {
        return Ok(Decision::Waiting {
            reason: "repository has no escrow deployed".to_string(),
        });
    };

    let chain = match issue.milestone_index {
        Some(index) => {
            TrustlessWorkAPI::new(state.clone())
                .fetch_milestone_state(contract_id, index)
                .await?
        }
        None => None,
    };

    if let Some(chain) = chain.as_ref() {
        if chain.released {
            let db_agrees = issue.status == "paid";
            return Ok(if db_agrees {
                Decision::Settled
            } else {
                Decision::RepairDatabase {
                    milestone_index: chain.index,
                }
            });
        }
        if chain.disputed || chain.resolved {
            return Ok(Decision::Blocked {
                reason: "on-chain milestone is disputed or resolved; it cannot be reassigned automatically".to_string(),
            });
        }
    }

    if issue.status == "paid" {
        return Ok(Decision::Blocked {
            reason: "database marks the payout as paid but the chain does not".to_string(),
        });
    }

    let payout_address = wallet
        .as_ref()
        .map(|w| w.address.trim())
        .filter(|a| !a.is_empty());

    let Some(payout_address) = payout_address else {
        return Ok(Decision::WaitForWallet {
            github_username: assignee.username.clone(),
        });
    };

    let payout_chain = wallet
        .as_ref()
        .map(|w| w.chain.as_str())
        .unwrap_or("stellar")
        .to_string();

    let Some(chain) = chain else {
        if issue.milestone_index.is_some() {
            return Ok(Decision::Blocked {
                reason: "on-chain milestone is missing; cannot verify the original reward amount"
                    .to_string(),
            });
        }
        return Ok(Decision::PushMilestone {
            payout_address: payout_address.to_string(),
            payout_chain,
        });
    };

    if chain.receiver.as_deref() != Some(payout_address) {
        if chain.amount != issue.reward_amount {
            return Ok(Decision::Blocked {
                reason: "cannot safely replace the escrow milestone after the reward amount was changed for a split payout".to_string(),
            });
        }
        warn!(
            issue = issue.github_issue_number,
            on_chain = chain.receiver.as_deref().unwrap_or("unset"),
            "on-chain milestone receiver is stale; re-pushing before any payout"
        );
        return Ok(Decision::PushMilestone {
            payout_address: payout_address.to_string(),
            payout_chain,
        });
    }

    let Some(escrow_amount) = chain.amount else {
        return Ok(Decision::Blocked {
            reason: "on-chain milestone amount is unavailable".to_string(),
        });
    };
    let payout_amount = issue.reward_amount.unwrap_or(Decimal::ZERO);
    if payout_amount <= Decimal::ZERO || payout_amount > escrow_amount {
        return Ok(Decision::Blocked {
            reason: format!(
                "stored payout amount ({payout_amount}) must be greater than zero and no more than the escrow amount ({escrow_amount})"
            ),
        });
    }

    match confirm_live_merge(state, repo, issue, assignee).await? {
        MergeConfirmation::Merged => {
            info!(
                issue = issue.github_issue_number,
                milestone = chain.index,
                "linked PR merge and author verified; authorizing release"
            );
        }
        MergeConfirmation::NotMerged { reason } => {
            return Ok(Decision::Waiting { reason });
        }
        MergeConfirmation::Blocked { reason } => {
            return Ok(Decision::Blocked { reason });
        }
    }

    if payout_amount < escrow_amount
        && get_maintainer_payout_wallet(state, repo.id, assignee.id)
            .await?
            .is_none()
    {
        return Ok(Decision::Waiting {
            reason: "a maintainer must connect a Stellar wallet for the split payout".to_string(),
        });
    }

    Ok(Decision::ReleasePayout {
        milestone_index: chain.index,
        escrow_amount,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MergeConfirmation {
    Merged,
    NotMerged { reason: String },
    Blocked { reason: String },
}

async fn confirm_live_merge(
    state: &AppState,
    repo: &Repo,
    issue: &Bounty,
    assignee: &Profile,
) -> Result<MergeConfirmation, AppError> {
    // Discover linked PRs live as well: a bounty can be added after the merge,
    // or the original merge webhook may have arrived before the assignment.
    let prs = crate::modules::github::auth::linked_pull_requests(
        state,
        repo.github_repo_id,
        &repo.full_name,
        issue.github_issue_number,
    )
    .await?;
    for number in prs {
        let pr =
            fetch_github_pull_request(state, repo.github_repo_id, &repo.full_name, number).await?;
        if confirm_payout_pull_request(&pr, issue.github_issue_number, Some(assignee.github_id))
            == MergeConfirmation::Merged
        {
            return Ok(MergeConfirmation::Merged);
        }
    }
    Ok(MergeConfirmation::NotMerged {
        reason: "no merged PR by the assigned contributor links to this issue".to_string(),
    })
}

fn confirm_payout_pull_request(
    pr: &GitHubPullRequest,
    issue_number: i32,
    assigned_github_id: Option<i64>,
) -> MergeConfirmation {
    if crate::modules::github::handlers::helpers::has_rejected_label(&pr.labels) {
        return MergeConfirmation::Blocked {
            reason: "the linked PR has been rejected".to_string(),
        };
    }
    if !pr.merged {
        return MergeConfirmation::NotMerged {
            reason: format!("PR #{} is not merged on GitHub", pr.number),
        };
    }

    if !extract_issue_numbers(pr.body.as_deref()).contains(&issue_number) {
        return MergeConfirmation::Blocked {
            reason: format!(
                "PR #{} no longer references issue #{issue_number}",
                pr.number
            ),
        };
    }

    if let Some(expected) = assigned_github_id {
        if pr.user.id != expected {
            return MergeConfirmation::Blocked {
                reason: "PR author does not match the assigned contributor".to_string(),
            };
        }
    }

    MergeConfirmation::Merged
}

pub async fn push_milestone(
    state: &AppState,
    ctx: &IssueContext,
    payout_address: &str,
    payout_chain: &str,
) -> Result<i32, AppError> {
    let milestone_index = TrustlessWorkAPI::new(state.clone())
        .push_milestone(&ctx.repo, &ctx.issue, payout_address, payout_chain)
        .await?;

    let contract_id = ctx.repo.escrow_contract_id.as_deref().unwrap_or("");
    let username = ctx
        .assignee
        .as_ref()
        .map(|p| p.username.as_str())
        .unwrap_or("contributor");

    // Send BountyLocked notification to assignee and maintainers
    if let Some(assignee) = &ctx.assignee {
        let n = Notify {
            recipient: assignee.id,
            kind: Kind::BountyLocked,
            title: format!("Bounty Locked: #{}", ctx.issue.github_issue_number),
            body: format!(
                "Your bounty of {} USDC is now locked in escrow",
                ctx.issue.reward_amount.unwrap_or(Decimal::ZERO)
            ),
            ref_id: Some(ctx.issue.id),
            data: serde_json::json!({
                "repoId": ctx.repo.id,
                "issueNumber": ctx.issue.github_issue_number,
                "milestoneIndex": milestone_index,
            }),
            dedupe_key: format!("locked:{}:{}", ctx.issue.id, milestone_index),
            actor: None,
        };
        Service::notify_contributor_quiet(state, n).await;
    }

    let n_maintainers = Notify {
        recipient: ctx.repo.id, // Placeholder; Service::notify_maintainers will set actual recipients
        kind: Kind::BountyLocked,
        title: format!("Bounty Locked: #{}", ctx.issue.github_issue_number),
        body: format!(
            "Bounty of {} USDC locked in escrow at milestone {}",
            ctx.issue.reward_amount.unwrap_or(Decimal::ZERO),
            milestone_index
        ),
        ref_id: Some(ctx.issue.id),
        data: serde_json::json!({
            "repoId": ctx.repo.id,
            "issueNumber": ctx.issue.github_issue_number,
            "milestoneIndex": milestone_index,
        }),
        dedupe_key: format!("locked:{}:{}", ctx.issue.id, milestone_index),
        actor: None,
    };
    Service::notify_maintainers_quiet(state, ctx.repo.id, n_maintainers).await;

    if let Err(error) = post_comment(
        state,
        &ctx.repo.full_name,
        ctx.issue.github_issue_number,
        &comments::bounty_locked(
            ctx.issue.reward_amount.unwrap_or(Decimal::ZERO),
            username,
            contract_id,
        ),
    )
    .await
    {
        warn!(%error, "failed to comment after pushing the milestone");
    }

    Ok(milestone_index)
}

pub async fn release_payout(
    state: &AppState,
    ctx: &IssueContext,
    milestone_index: i32,
    escrow_amount: Decimal,
) -> Result<(), AppError> {
    let payout_amount = ctx.issue.reward_amount.unwrap_or(Decimal::ZERO);
    if payout_amount == escrow_amount {
        release_full(state, ctx).await
    } else {
        release_split(state, ctx, milestone_index, escrow_amount, payout_amount).await
    }
}

async fn release_full(state: &AppState, ctx: &IssueContext) -> Result<(), AppError> {
    let tx_hash = TrustlessWorkAPI::new(state.clone())
        .release_milestone(&ctx.repo, &ctx.issue)
        .await?;

    update_assignment_payout_status(state, ctx.issue.id, "released", Some(&tx_hash)).await?;
    update_bounty_status(state, ctx.issue.id, "paid", None).await?;

    let username = ctx
        .assignee
        .as_ref()
        .map(|p| p.username.as_str())
        .unwrap_or("contributor");
    let contract_id = ctx.repo.escrow_contract_id.as_deref().unwrap_or("");
    let explorer_url = explorer_tx_url(state, &tx_hash, contract_id);
    let reward = ctx.issue.reward_amount.unwrap_or(Decimal::ZERO);

    // Send PayoutReleased notification to assignee
    if let Some(assignee) = &ctx.assignee {
        let n = Notify {
            recipient: assignee.id,
            kind: Kind::PayoutReleased,
            title: format!("Bounty Payout Released: #{}", ctx.issue.github_issue_number),
            body: format!("Your bounty payout of {} USDC has been released", reward),
            ref_id: Some(ctx.issue.id),
            data: serde_json::json!({
                "repoId": ctx.repo.id,
                "issueNumber": ctx.issue.github_issue_number,
                "amount": reward.to_string(),
            }),
            dedupe_key: format!("released:{}:{}", ctx.issue.id, reward),
            actor: None,
        };
        Service::notify_contributor_quiet(state, n).await;
    }

    // Send PayoutReleased notification to maintainers
    let n_maintainers = Notify {
        recipient: ctx.repo.id, // Placeholder; Service::notify_maintainers will set actual recipients
        kind: Kind::PayoutReleased,
        title: format!("Bounty Payout Released: #{}", ctx.issue.github_issue_number),
        body: format!("Bounty payout of {} USDC released to @{}", reward, username),
        ref_id: Some(ctx.issue.id),
        data: serde_json::json!({
            "repoId": ctx.repo.id,
            "issueNumber": ctx.issue.github_issue_number,
            "amount": reward.to_string(),
        }),
        dedupe_key: format!("released:{}:{}", ctx.issue.id, reward),
        actor: None,
    };
    Service::notify_maintainers_quiet(state, ctx.repo.id, n_maintainers).await;

    if let Err(error) = post_comment(
        state,
        &ctx.repo.full_name,
        ctx.issue.github_issue_number,
        &comments::payout_released(reward, username, &explorer_url),
    )
    .await
    {
        warn!(%error, "failed to comment after releasing the bounty");
    }

    info!(
        issue = ctx.issue.github_issue_number,
        %tx_hash,
        "bounty released automatically"
    );

    Ok(())
}

async fn release_split(
    state: &AppState,
    ctx: &IssueContext,
    milestone_index: i32,
    reward: Decimal,
    contributor_payout_amount: Decimal,
) -> Result<(), AppError> {
    let assignee = ctx
        .assignee
        .as_ref()
        .ok_or_else(|| AppError::internal("split release requires an assignee"))?;

    let wallet = ctx
        .wallet
        .as_ref()
        .ok_or_else(|| AppError::internal("split release requires a wallet"))?;

    let contract_id = ctx
        .repo
        .escrow_contract_id
        .as_deref()
        .ok_or_else(|| AppError::bad_request("No escrow deployed"))?;

    let contributor_wallet = wallet.address.as_str();
    let maintainer_wallet = get_maintainer_payout_wallet(state, ctx.repo.id, assignee.id).await?;

    let Some(maintainer_wallet) = maintainer_wallet else {
        post_maintainer_comment(
            state,
            &ctx.repo,
            ctx.issue.github_issue_number,
            &comments::split_payout_waiting_for_wallet(&state.config.app_url),
        )
        .await?;
        return Err(AppError::internal(
            "split payout is waiting for a maintainer wallet",
        ));
    };

    let split = crate::modules::bounty::payout::PayoutSplit::from_contributor_amount(
        reward,
        contributor_payout_amount,
    )?;
    let contributor_amount = split.contributor_amount;
    let maintainer_amount = split.maintainer_amount;

    dispute_milestone(
        state,
        contract_id,
        milestone_index,
        &state.config.platform_stellar_public_key,
    )
    .await?;

    let distributions = split.distributions(contributor_wallet, &maintainer_wallet)?;

    resolve_milestone_dispute(state, &ctx.repo, milestone_index, reward, distributions).await?;

    // shortcut: split release does not surface a single tx hash (resolve_milestone_dispute
    // returns (); the send happens inside it). Upgrade when that returns the hash.
    update_assignment_payout_status(state, ctx.issue.id, "released", None).await?;
    update_bounty_status(state, ctx.issue.id, "paid", None).await?;

    // Send PayoutReleased notification to assignee
    let n = Notify {
        recipient: assignee.id,
        kind: Kind::PayoutReleased,
        title: format!("Bounty Payout Released: #{}", ctx.issue.github_issue_number),
        body: format!(
            "Your payout of {} USDC has been released",
            contributor_amount
        ),
        ref_id: Some(ctx.issue.id),
        data: serde_json::json!({
            "repoId": ctx.repo.id,
            "issueNumber": ctx.issue.github_issue_number,
            "amount": contributor_amount.to_string(),
        }),
        dedupe_key: format!(
            "released:{}:{}:{}",
            ctx.issue.id, reward, contributor_amount
        ),
        actor: None,
    };
    Service::notify_contributor_quiet(state, n).await;

    // Send PayoutReleased notification to maintainers
    let n_maintainers = Notify {
        recipient: ctx.repo.id, // Placeholder; Service::notify_maintainers will set actual recipients
        kind: Kind::PayoutReleased,
        title: format!("Bounty Payout Released: #{}", ctx.issue.github_issue_number),
        body: format!(
            "Split bounty payout released: contributor gets {} USDC, maintainer gets {} USDC",
            contributor_amount, maintainer_amount
        ),
        ref_id: Some(ctx.issue.id),
        data: serde_json::json!({
            "repoId": ctx.repo.id,
            "issueNumber": ctx.issue.github_issue_number,
            "amount": reward.to_string(),
        }),
        dedupe_key: format!(
            "released:{}:{}:{}",
            ctx.issue.id, reward, contributor_amount
        ),
        actor: None,
    };
    Service::notify_maintainers_quiet(state, ctx.repo.id, n_maintainers).await;

    if let Err(error) = post_comment(
        state,
        &ctx.repo.full_name,
        ctx.issue.github_issue_number,
        &comments::split_payout_released(
            contributor_amount,
            maintainer_amount,
            &assignee.username,
            contract_id,
        ),
    )
    .await
    {
        warn!(%error, "failed to comment after releasing the split payout");
    }

    info!(
        issue = ctx.issue.github_issue_number,
        contributor_amount = %contributor_amount,
        "split bounty released automatically"
    );

    Ok(())
}

pub async fn repair_database(
    state: &AppState,
    ctx: &IssueContext,
    milestone_index: i32,
) -> Result<(), AppError> {
    if ctx.issue.status != "paid" {
        update_assignment_payout_status(state, ctx.issue.id, "released", None).await?;
    }

    if ctx.issue.status != "paid" {
        update_bounty_status(state, ctx.issue.id, "paid", None).await?;
    }

    warn!(
        issue = ctx.issue.github_issue_number,
        milestone_index, "milestone was already released on-chain; repaired Postgres only"
    );

    Ok(())
}

pub async fn notify_waiting_for_wallet(
    state: &AppState,
    ctx: &IssueContext,
    github_username: &str,
) -> Result<(), AppError> {
    let connect_url = format!("{}/profile", state.config.app_url);

    post_comment(
        state,
        &ctx.repo.full_name,
        ctx.issue.github_issue_number,
        &comments::payout_waiting_for_wallet(
            ctx.issue.reward_amount.unwrap_or(Decimal::ZERO),
            github_username,
            &connect_url,
        ),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_externally_blocked_states_ask_for_a_recheck() {
        assert!(Decision::WaitForWallet {
            github_username: "octocat".to_string()
        }
        .wants_recheck());
        assert!(Decision::Waiting {
            reason: "still open".to_string()
        }
        .wants_recheck());

        assert!(!Decision::Settled.wants_recheck());
        assert!(!Decision::Blocked {
            reason: "receiver mismatch".to_string()
        }
        .wants_recheck());
        assert!(!Decision::ReleasePayout {
            milestone_index: 0,
            escrow_amount: Decimal::ONE,
        }
        .wants_recheck());
    }

    fn pull(merged: bool, body: &str, user_id: i64) -> GitHubPullRequest {
        GitHubPullRequest {
            number: 12,
            state: if merged { "closed" } else { "open" }.to_string(),
            merged,
            body: Some(body.to_string()),
            user: crate::modules::github::auth::GitHubPullUser { id: user_id },
            labels: Vec::new(),
        }
    }

    #[test]
    fn payout_requires_a_live_merged_pr_linked_to_the_issue() {
        assert_eq!(
            confirm_payout_pull_request(&pull(true, "Closes #7", 42), 7, Some(42)),
            MergeConfirmation::Merged
        );
    }

    #[test]
    fn one_pr_authorizes_each_linked_issue_only_for_its_assignee() {
        let mut pr = pull(true, "Closes #7, fixes #8\nResolves #9\nCloses #7", 42);
        for number in [7, 8, 9] {
            assert_eq!(
                confirm_payout_pull_request(&pr, number, Some(42)),
                MergeConfirmation::Merged
            );
            assert!(matches!(
                confirm_payout_pull_request(&pr, number, Some(99)),
                MergeConfirmation::Blocked { .. }
            ));
        }
        assert!(matches!(
            confirm_payout_pull_request(&pr, 10, Some(42)),
            MergeConfirmation::Blocked { .. }
        ));
        pr.merged = false;
        assert!(matches!(
            confirm_payout_pull_request(&pr, 9, Some(42)),
            MergeConfirmation::NotMerged { .. }
        ));
        pr.merged = true;
        pr.labels.push(serde_json::json!({"name": "rejected"}));
        assert!(matches!(
            confirm_payout_pull_request(&pr, 9, Some(42)),
            MergeConfirmation::Blocked { .. }
        ));
    }

    #[test]
    fn a_closed_unmerged_pr_does_not_release_the_payout() {
        assert!(matches!(
            confirm_payout_pull_request(&pull(false, "Closes #7", 42), 7, Some(42)),
            MergeConfirmation::NotMerged { .. }
        ));
    }

    #[test]
    fn a_merged_pr_for_a_different_issue_is_blocked() {
        assert!(matches!(
            confirm_payout_pull_request(&pull(true, "Closes #99", 42), 7, Some(42)),
            MergeConfirmation::Blocked { .. }
        ));
    }

    #[test]
    fn a_merged_pr_by_someone_else_is_blocked() {
        assert!(matches!(
            confirm_payout_pull_request(&pull(true, "Fixes #7", 99), 7, Some(42)),
            MergeConfirmation::Blocked { .. }
        ));
    }

    #[test]
    fn rejected_merged_pr_does_not_authorize_payment() {
        let mut pr = pull(true, "Closes #7", 42);
        pr.labels.push(serde_json::json!({"name": "rejected"}));
        assert!(matches!(
            confirm_payout_pull_request(&pr, 7, Some(42)),
            MergeConfirmation::Blocked { .. }
        ));
    }
}
