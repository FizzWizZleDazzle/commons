//! Dashboard pages for server admins: users and projects.

use askama::Template;
use axum::Router;
use axum::extract::{Form, Path, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use serde::Deserialize;

use crate::account::{self, Session, UserInfo};
use crate::error::Error;
use crate::store::{self, MemberInfo, ProjectRow};
use crate::web::{Chrome, PageError, SignedIn, Web, check_csrf, render_page};

type PageResult = Result<Response, PageError>;

pub fn router(web: Web) -> Router {
    Router::new()
        .route("/admin", get(|| async { Redirect::to("/admin/users") }))
        .route("/admin/users", get(users).post(create_user))
        .route("/admin/users/{name}/password", post(reset_password))
        .route("/admin/users/{name}/admin", post(toggle_admin))
        .route("/admin/users/{name}/delete", post(delete_user))
        .route("/admin/projects", get(projects).post(create_project))
        .route("/admin/projects/{slug}", get(project))
        .route("/admin/projects/{slug}/members", post(set_member))
        .with_state(web)
}

/// Only server admins get past this.
fn require_admin(s: &Session) -> Result<(), PageError> {
    if s.caller.is_admin {
        Ok(())
    } else {
        Err(PageError(Error::Forbidden(
            "Only server admins can open this page.".into(),
        )))
    }
}

// ---------------------------------------------------------------- users

#[derive(Template)]
#[template(path = "admin_users.html")]
struct UsersPage {
    c: Chrome,
    users: Vec<UserInfo>,
    /// A password just set for a user: (name, password). Shown once.
    issued: Option<(String, String)>,
    notice: Option<String>,
    error: Option<String>,
}

async fn users_view(
    web: &Web,
    s: &Session,
    issued: Option<(String, String)>,
    notice: Option<String>,
    error: Option<String>,
) -> PageResult {
    let users = account::list_users(&web.store.pool).await?;
    let c = web.chrome(s, "", "admin").await?;
    Ok(render_page(&UsersPage {
        c,
        users,
        issued,
        notice,
        error,
    }))
}

async fn users(State(web): State<Web>, SignedIn(s): SignedIn) -> PageResult {
    require_admin(&s)?;
    users_view(&web, &s, None, None, None).await
}

#[derive(Deserialize)]
struct NewUser {
    csrf: String,
    name: String,
    admin: Option<String>,
}

async fn create_user(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Form(f): Form<NewUser>,
) -> PageResult {
    require_admin(&s)?;
    check_csrf(&s, &f.csrf)?;
    let name = f.name.trim().to_lowercase();
    let id = match account::create_user(&web.store.pool, &name, f.admin.is_some()).await {
        Ok(id) => id,
        Err(Error::Conflict(_)) => {
            return users_view(
                &web,
                &s,
                None,
                None,
                Some(format!("A user named {name} already exists.")),
            )
            .await;
        }
        Err(e @ Error::BadRequest(_)) => {
            return users_view(&web, &s, None, None, Some(e.to_string())).await;
        }
        Err(e) => return Err(e.into()),
    };
    let password = account::generate_password();
    account::set_password(&web.store.pool, id, &password).await?;
    users_view(&web, &s, Some((name, password)), None, None).await
}

#[derive(Deserialize)]
struct CsrfOnly {
    csrf: String,
}

async fn reset_password(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Path(name): Path<String>,
    Form(f): Form<CsrfOnly>,
) -> PageResult {
    require_admin(&s)?;
    check_csrf(&s, &f.csrf)?;
    let id = account::user_id(&web.store.pool, &name).await?;
    let password = account::generate_password();
    account::set_password(&web.store.pool, id, &password).await?;
    if name == s.caller.user {
        // Setting a password signs out every session, this one included.
        return Ok(Redirect::to("/login").into_response());
    }
    users_view(&web, &s, Some((name, password)), None, None).await
}

#[derive(Deserialize)]
struct AdminFlag {
    csrf: String,
    admin: String,
}

async fn toggle_admin(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Path(name): Path<String>,
    Form(f): Form<AdminFlag>,
) -> PageResult {
    require_admin(&s)?;
    check_csrf(&s, &f.csrf)?;
    let admin = f.admin == "true";
    if name == s.caller.user && !admin {
        return users_view(
            &web,
            &s,
            None,
            None,
            Some("You cannot remove your own admin access.".into()),
        )
        .await;
    }
    account::set_admin(&web.store.pool, &name, admin).await?;
    let msg = if admin {
        format!("{name} is now a server admin.")
    } else {
        format!("{name} is no longer a server admin.")
    };
    users_view(&web, &s, None, Some(msg), None).await
}

async fn delete_user(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Path(name): Path<String>,
    Form(f): Form<CsrfOnly>,
) -> PageResult {
    require_admin(&s)?;
    check_csrf(&s, &f.csrf)?;
    if name == s.caller.user {
        return users_view(
            &web,
            &s,
            None,
            None,
            Some("You cannot delete your own account.".into()),
        )
        .await;
    }
    account::delete_user(&web.store.pool, &name).await?;
    users_view(&web, &s, None, Some(format!("Deleted {name}.")), None).await
}

// ---------------------------------------------------------------- projects

#[derive(Template)]
#[template(path = "admin_projects.html")]
struct ProjectsPage {
    c: Chrome,
    rows: Vec<ProjectRow>,
    users: Vec<UserInfo>,
    error: Option<String>,
}

async fn projects_view(web: &Web, s: &Session, error: Option<String>) -> PageResult {
    let rows = store::all_projects(&web.store.pool).await?;
    let users = account::list_users(&web.store.pool).await?;
    let c = web.chrome(s, "", "admin").await?;
    Ok(render_page(&ProjectsPage {
        c,
        rows,
        users,
        error,
    }))
}

async fn projects(State(web): State<Web>, SignedIn(s): SignedIn) -> PageResult {
    require_admin(&s)?;
    projects_view(&web, &s, None).await
}

#[derive(Deserialize)]
struct NewProject {
    csrf: String,
    slug: String,
    name: String,
    owner: String,
}

async fn create_project(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Form(f): Form<NewProject>,
) -> PageResult {
    require_admin(&s)?;
    check_csrf(&s, &f.csrf)?;
    let slug = f.slug.trim().to_lowercase();
    let owner = account::user_id(&web.store.pool, f.owner.trim()).await?;
    match store::insert_project(&web.store.pool, &slug, &f.name, Some(owner)).await {
        Ok(_) => Ok(Redirect::to(&format!("/admin/projects/{slug}")).into_response()),
        Err(Error::Conflict(_)) => {
            projects_view(
                &web,
                &s,
                Some(format!("A project named {slug} already exists.")),
            )
            .await
        }
        Err(e @ Error::BadRequest(_)) => projects_view(&web, &s, Some(e.to_string())).await,
        Err(e) => Err(e.into()),
    }
}

#[derive(Template)]
#[template(path = "admin_project.html")]
struct ProjectPage {
    c: Chrome,
    slug: String,
    name: String,
    members: Vec<MemberInfo>,
    others: Vec<String>,
}

async fn project(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Path(slug): Path<String>,
) -> PageResult {
    require_admin(&s)?;
    let name: String = sqlx::query_scalar("SELECT name FROM projects WHERE slug = $1")
        .bind(&slug)
        .fetch_optional(&web.store.pool)
        .await?
        .ok_or_else(|| PageError(Error::NotFound(format!("project '{slug}' not found"))))?;
    let members = web.store.members(&s.caller, Some(&slug)).await?;
    let others = account::list_users(&web.store.pool)
        .await?
        .into_iter()
        .map(|u| u.name)
        .filter(|n| !members.iter().any(|m| &m.user == n))
        .collect();
    let c = web.chrome(&s, "", "admin").await?;
    Ok(render_page(&ProjectPage {
        c,
        slug,
        name,
        members,
        others,
    }))
}

#[derive(Deserialize)]
struct Member {
    csrf: String,
    user: String,
    role: String,
}

async fn set_member(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Path(slug): Path<String>,
    Form(f): Form<Member>,
) -> PageResult {
    require_admin(&s)?;
    check_csrf(&s, &f.csrf)?;
    let pid = store::project_id(&web.store.pool, &slug).await?;
    store::set_member(&web.store.pool, pid, f.user.trim(), &f.role).await?;
    Ok(Redirect::to(&format!("/admin/projects/{slug}")).into_response())
}
