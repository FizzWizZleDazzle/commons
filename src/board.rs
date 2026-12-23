//! The kanban board. Its cards are the steps of a project's active plans, so
//! agents move them with the plan tools and people move them here.

use askama::Template;
use axum::Router;
use axum::extract::{Form, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use uuid::Uuid;

use crate::account::Session;
use crate::auth::Role;
use crate::error::{Error, Result};
use crate::store::{Plan, Step, StepChange};
use crate::web::{Chrome, PageError, SignedIn, Web, addresses, can_write, check_csrf, render_page};

type PageResult = std::result::Result<Response, PageError>;

pub fn router(web: Web) -> Router {
    Router::new()
        .route("/p/{project}/board", get(board).post(add_card))
        .route("/plan/{id}/steps/{index}", post(change_card))
        .with_state(web)
}

/// The choices in a card's menu.
const STATUSES: [(&str, &str); 4] = [
    ("todo", "To do"),
    ("doing", "Doing"),
    ("done", "Done"),
    ("skipped", "Skipped"),
];

struct Card {
    plan: Uuid,
    plan_title: String,
    index: usize,
    step: Step,
}

struct Column {
    /// The status a card gets when it is dropped here.
    status: &'static str,
    name: &'static str,
    cards: Vec<Card>,
}

/// Sorts steps into columns. Skipped steps are finished too, so they share
/// the last column.
fn columns(plans: &[Plan]) -> Vec<Column> {
    STATUSES[..3]
        .iter()
        .map(|&(status, name)| Column {
            status,
            name,
            cards: plans
                .iter()
                .flat_map(|p| p.steps.0.iter().enumerate().map(move |(i, s)| (p, i, s)))
                .filter(|(_, _, s)| {
                    s.status == status || (status == "done" && s.status == "skipped")
                })
                .map(|(p, index, step)| Card {
                    plan: p.id,
                    plan_title: p.title.clone(),
                    index,
                    step: step.clone(),
                })
                .collect(),
        })
        .collect()
}

/// What the "Add card" form holds.
#[derive(Deserialize, Default)]
struct CardForm {
    csrf: String,
    text: String,
    /// Id of the plan the card goes into. Empty starts a new plan.
    #[serde(default)]
    plan: String,
    #[serde(default)]
    plan_title: String,
    #[serde(default)]
    owner: String,
}

#[derive(Template)]
#[template(path = "board.html")]
struct BoardPage {
    c: Chrome,
    plans: Vec<Plan>,
    columns: Vec<Column>,
    statuses: [(&'static str, &'static str); 4],
    addresses: Vec<String>,
    can_write: bool,
    draft: CardForm,
    error: Option<String>,
}

async fn view(
    web: &Web,
    s: &Session,
    project: &str,
    draft: CardForm,
    error: Option<String>,
) -> PageResult {
    let plans = web.store.active_plans(&s.caller, project).await?;
    let failed = error.is_some();
    let mut page = render_page(&BoardPage {
        columns: columns(&plans),
        plans,
        statuses: STATUSES,
        addresses: addresses(web, s, project).await?,
        can_write: can_write(web, s, project).await,
        draft,
        error,
        c: web.chrome(s, project, "board").await?,
    });
    if failed {
        *page.status_mut() = StatusCode::BAD_REQUEST;
    }
    Ok(page)
}

async fn board(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Path(project): Path<String>,
) -> PageResult {
    view(&web, &s, &project, CardForm::default(), None).await
}

fn to_board(project: &str) -> Response {
    Redirect::to(&format!("/p/{project}/board")).into_response()
}

/// Refuses owners that could not receive the assignment.
async fn check_owner(web: &Web, s: &Session, project: &str, owner: &str) -> Result<()> {
    if owner.is_empty() {
        return Ok(());
    }
    if owner == "*" {
        return Err(Error::BadRequest(
            "a card belongs to one agent or person, not everyone".into(),
        ));
    }
    let p = web
        .store
        .project(&s.caller, Some(project), Role::Write)
        .await?;
    web.store.check_recipient(&p, owner).await
}

/// Tells the new owner about their card.
async fn notify(web: &Web, s: &Session, project: &str, plan: &Plan, index: usize) -> Result<()> {
    let Some(step) = plan.steps.0.get(index) else {
        return Ok(());
    };
    let Some(owner) = &step.owner else {
        return Ok(());
    };
    let subject: String = format!("Assigned to you: {}", step.text)
        .chars()
        .take(200)
        .collect();
    let mut body = format!(
        "{}\n\nThis is step {index} of the plan \"{}\" ({}).",
        step.text, plan.title, plan.id
    );
    if let Some(note) = &step.note {
        body.push_str(&format!("\nNote: {note}"));
    }
    body.push_str(
        "\n\nRead the plan with plan_get. Set the step to doing with plan_update when you start, \
         and to done when you finish.",
    );
    web.store
        .send(&s.caller, Some(project), owner, &subject, &body, None)
        .await?;
    Ok(())
}

async fn try_add(web: &Web, s: &Session, project: &str, f: &CardForm) -> Result<()> {
    let text = f.text.trim();
    if text.is_empty() {
        return Err(Error::BadRequest("write what needs doing".into()));
    }
    let owner = f.owner.trim().to_lowercase();
    check_owner(web, s, project, &owner).await?;
    let owner = (!owner.is_empty()).then_some(owner);

    let (id, index) = if f.plan.is_empty() {
        let title = f.plan_title.trim();
        if title.is_empty() {
            return Err(Error::BadRequest("give the new plan a title".into()));
        }
        let step = Step {
            text: text.into(),
            status: "todo".into(),
            owner: owner.clone(),
            note: None,
        };
        let id = web
            .store
            .create_plan(&s.caller, Some(project), title, "", vec![step], "active")
            .await?;
        (id, 0)
    } else {
        let id = Uuid::parse_str(&f.plan).map_err(|_| Error::BadRequest("pick a plan".into()))?;
        // The form names a project; the plan has to be one of its own.
        if web.store.plan_slug(id).await? != project {
            return Err(Error::BadRequest(
                "that plan belongs to another project".into(),
            ));
        }
        let change = StepChange {
            index: None,
            text: Some(text.into()),
            status: None,
            owner: owner.clone(),
            note: None,
        };
        let plan = web
            .store
            .update_plan(&s.caller, id, None, None, None, vec![change])
            .await?;
        // Another agent may have added a step in the meantime.
        let index = plan
            .steps
            .0
            .iter()
            .rposition(|x| x.text == text && x.owner == owner)
            .unwrap_or(plan.steps.0.len().saturating_sub(1));
        (id, index)
    };
    if owner.is_some() {
        let plan = web.store.plan(&s.caller, id).await?;
        notify(web, s, project, &plan, index).await?;
    }
    Ok(())
}

async fn add_card(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Path(project): Path<String>,
    Form(f): Form<CardForm>,
) -> PageResult {
    check_csrf(&s, &f.csrf)?;
    match try_add(&web, &s, &project, &f).await {
        Ok(()) => Ok(to_board(&project)),
        Err(e @ (Error::BadRequest(_) | Error::NotFound(_))) => {
            view(&web, &s, &project, f, Some(e.to_string())).await
        }
        Err(e) => Err(e.into()),
    }
}

/// Moving a card sends only the status; its menu sends the owner too.
#[derive(Deserialize)]
struct ChangeForm {
    csrf: String,
    status: Option<String>,
    owner: Option<String>,
}

async fn change_card(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Path((id, index)): Path<(Uuid, usize)>,
    Form(f): Form<ChangeForm>,
) -> PageResult {
    check_csrf(&s, &f.csrf)?;
    let before = web.store.plan(&s.caller, id).await?;
    let project = web.store.plan_slug(id).await?;
    let old_owner = before
        .steps
        .0
        .get(index)
        .and_then(|x| x.owner.clone())
        .unwrap_or_default();
    let owner = f
        .owner
        .map(|o| o.trim().to_lowercase())
        .filter(|o| *o != old_owner);
    if let Some(o) = &owner {
        check_owner(&web, &s, &project, o).await?;
    }
    let change = StepChange {
        index: Some(index),
        text: None,
        status: f.status,
        owner: owner.clone(),
        note: None,
    };
    let plan = web
        .store
        .update_plan(&s.caller, id, None, None, None, vec![change])
        .await?;
    let open = plan
        .steps
        .0
        .get(index)
        .is_some_and(|x| matches!(x.status.as_str(), "todo" | "doing"));
    if open && owner.is_some_and(|o| !o.is_empty()) {
        notify(&web, &s, &project, &plan, index).await?;
    }
    Ok(to_board(&project))
}
