// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::collections::{HashMap, HashSet};

use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter,
    QueryOrder, QuerySelect, Set, TransactionTrait,
};
use uuid::Uuid;

use crate::{
    auth::{
        error::AuthError,
        permissions::{PERMISSION_MCP_ADMIN, PERMISSION_MCP_DELEGATE},
    },
    dto::mcp::{McpAccessRuleInput, McpResolvedVia, McpServerAccessUpdate},
    error::AppError,
    models::{
        departments, mcp_access_policies,
        mcp_access_policies::{McpAccessTarget, McpAccessType, McpPermission},
        mcp_servers, mcp_tool_chat_grants, mcp_tools, roles, user_role_assignments, users,
    },
    services::authorization::{AuthorizationService, PermissionScopeMode, is_path_within_scope},
};

#[derive(Clone, Debug)]
pub struct McpAccessContext {
    pub user_id: Uuid,
    pub department_id: Option<Uuid>,
    pub department_path: Option<String>,
    pub department_depth: Option<i32>,
    pub role_ids: HashSet<Uuid>,
    pub role_names: HashSet<String>,
    pub is_admin: bool,
}

#[derive(Clone, Debug)]
pub struct ResolvedAccess {
    pub permission: McpPermission,
    pub resolved_via: McpResolvedVia,
    pub priority: i32,
    pub decided_by: Option<Uuid>,
}

#[derive(Debug, sea_orm::FromQueryResult)]
struct DepartmentPath {
    id: Uuid,
    path: String,
    depth: i32,
}

pub struct McpAccessResolver<'a> {
    context: &'a McpAccessContext,
    departments: HashMap<Uuid, DepartmentPath>,
    admin_tool_rule_creators: HashSet<Uuid>,
}

impl<'a> McpAccessResolver<'a> {
    pub async fn load<C: ConnectionTrait>(
        db: &C,
        context: &'a McpAccessContext,
        rules: &[mcp_access_policies::Model],
    ) -> Result<Self, AppError> {
        let ids: HashSet<Uuid> = rules
            .iter()
            .filter(|rule| rule.access_type == McpAccessType::Department)
            .filter_map(|rule| rule.department_id)
            .collect();
        let departments = if context.department_id.is_some()
            && context.department_path.is_some()
            && context.department_depth.is_some()
            && !ids.is_empty()
        {
            departments::Entity::find()
                .select_only()
                .column(departments::Column::Id)
                // SeaORM cannot deserialize PostgreSQL ltree directly into String.
                .column_as(Expr::cust("path::text"), "path")
                .column(departments::Column::Depth)
                .filter(departments::Column::Id.is_in(ids))
                .into_model::<DepartmentPath>()
                .all(db)
                .await
                .map_err(|e| {
                    eprintln!("mcp department paths lookup error: {e}");
                    AppError::DbTimeout
                })?
                .into_iter()
                .map(|department| (department.id, department))
                .collect()
        } else {
            HashMap::new()
        };
        let mut admin_tool_rule_creators = HashSet::new();
        let creators: HashSet<Uuid> = rules
            .iter()
            .filter(|rule| rule.target_type == McpAccessTarget::Tool)
            .filter_map(|rule| rule.created_by)
            .collect();
        let authz = AuthorizationService::new(db);
        for creator in creators {
            let is_admin = authz
                .user_has_permission(
                    creator,
                    PERMISSION_MCP_ADMIN,
                    None,
                    PermissionScopeMode::RequireOrgWide,
                )
                .await
                .map_err(|e| {
                    eprintln!("mcp tool rule creator lookup error: {e:?}");
                    AppError::DbTimeout
                })?;
            if is_admin {
                admin_tool_rule_creators.insert(creator);
            }
        }
        Ok(Self {
            context,
            departments,
            admin_tool_rule_creators,
        })
    }

    pub fn server(
        &self,
        server: &mcp_servers::Model,
        rules: &[mcp_access_policies::Model],
    ) -> ResolvedAccess {
        if let Some(resolved) = resolve_access_from_rules(self.context, rules, &self.departments) {
            return resolved;
        }
        let permission = match server.default_access {
            mcp_servers::McpDefaultAccess::AllUsers => McpPermission::Full,
            mcp_servers::McpDefaultAccess::AdminOnly if self.context.is_admin => {
                McpPermission::Full
            }
            mcp_servers::McpDefaultAccess::AdminOnly
            | mcp_servers::McpDefaultAccess::ExplicitOnly => McpPermission::Denied,
        };
        ResolvedAccess {
            permission,
            resolved_via: McpResolvedVia::ServerDefault,
            priority: 0,
            decided_by: None,
        }
    }

    pub fn tool(
        &self,
        tool: &mcp_tools::Model,
        server_access: &ResolvedAccess,
        rules: &[mcp_access_policies::Model],
    ) -> ResolvedAccess {
        if tool.inherit_access_from_server {
            return ResolvedAccess {
                permission: server_access.permission,
                resolved_via: McpResolvedVia::InheritedFromServer,
                priority: server_access.priority,
                decided_by: server_access.decided_by,
            };
        }
        let decided = resolve_access_from_rules(self.context, rules, &self.departments).unwrap_or(
            ResolvedAccess {
                permission: McpPermission::Denied,
                resolved_via: McpResolvedVia::ToolDefault,
                priority: 0,
                decided_by: None,
            },
        );
        // A tool that stops inheriting still honours an explicit server rule that grants less, so
        // a later server deny also revokes tool grants; only a tool rule made by an org-wide MCP
        // admin (or a role rule, which only admins write) may lift it as a deliberate exception.
        let server_rule_decided = matches!(
            server_access.resolved_via,
            McpResolvedVia::UserRule
                | McpResolvedVia::DepartmentRule
                | McpResolvedVia::DepartmentInherited
                | McpResolvedVia::RoleRule
        );
        let lifted_by_admin = matches!(decided.resolved_via, McpResolvedVia::RoleRule)
            || decided
                .decided_by
                .is_none_or(|creator| self.admin_tool_rule_creators.contains(&creator));
        if server_rule_decided
            && permission_rank(decided.permission) > permission_rank(server_access.permission)
            && !lifted_by_admin
        {
            return server_access.clone();
        }
        decided
    }
}

pub async fn build_access_context<C: ConnectionTrait>(
    db: &C,
    user_id: Uuid,
) -> Result<McpAccessContext, AppError> {
    let user = users::Entity::find_by_id(user_id)
        .one(db)
        .await
        .map_err(|e| {
            eprintln!("mcp access user lookup error: {e}");
            AppError::DbTimeout
        })?
        .ok_or(AppError::ResourceNotFound)?;

    let (department_path, department_depth) = match user.department_id {
        Some(dept_id) => department_path(db, dept_id).await?.unzip(),
        None => (None, None),
    };

    let role_ids = user_role_assignments::Entity::find()
        .select_only()
        .column(user_role_assignments::Column::RoleId)
        .filter(user_role_assignments::Column::UserId.eq(user_id))
        .filter(user_role_assignments::Column::ScopeDepartmentId.is_null())
        .into_tuple::<Uuid>()
        .all(db)
        .await
        .map_err(|e| {
            eprintln!("role id lookup error: {e}");
            AppError::DbTimeout
        })?
        .into_iter()
        .collect::<HashSet<_>>();

    let role_names = if role_ids.is_empty() {
        HashSet::new()
    } else {
        roles::Entity::find()
            .select_only()
            .column(roles::Column::Name)
            .filter(roles::Column::Id.is_in(role_ids.iter().copied()))
            .into_tuple::<String>()
            .all(db)
            .await
            .map_err(|e| {
                eprintln!("role name lookup error: {e}");
                AppError::DbTimeout
            })?
            .into_iter()
            .collect::<HashSet<_>>()
    };

    let authz = AuthorizationService::new(db);
    let is_admin = authz
        .user_has_permission(
            user_id,
            PERMISSION_MCP_ADMIN,
            None,
            PermissionScopeMode::RequireOrgWide,
        )
        .await
        .map_err(|e| {
            eprintln!("mcp admin permission lookup error: {e:?}");
            AppError::DbTimeout
        })?;

    Ok(McpAccessContext {
        user_id,
        department_id: user.department_id,
        department_path,
        department_depth,
        role_ids,
        role_names,
        is_admin,
    })
}

async fn department_path<C: ConnectionTrait>(
    db: &C,
    department_id: Uuid,
) -> Result<Option<(String, i32)>, AppError> {
    #[derive(Debug, sea_orm::FromQueryResult)]
    struct DeptPathRowDb {
        #[sea_orm(from_alias = "path")]
        path: String,
        #[sea_orm(from_alias = "depth")]
        depth: i32,
    }
    departments::Entity::find_by_id(department_id)
        .select_only()
        // SeaORM cannot deserialize PostgreSQL ltree directly into String.
        .column_as(Expr::cust("path::text"), "path")
        .column_as(departments::Column::Depth, "depth")
        .into_model::<DeptPathRowDb>()
        .one(db)
        .await
        .map(|row| row.map(|row| (row.path, row.depth)))
        .map_err(|e| {
            eprintln!("department lookup error: {e}");
            AppError::DbTimeout
        })
}

fn permission_rank(permission: McpPermission) -> u8 {
    match permission {
        McpPermission::Denied => 0,
        McpPermission::ReadOnly => 1,
        McpPermission::Full => 2,
    }
}

pub fn delegation_within_ceiling(holder: McpPermission, requested: McpPermission) -> bool {
    permission_rank(requested) <= permission_rank(holder)
}

pub struct AccessRuleChange {
    pub access_type: McpAccessType,
    pub user_id: Option<Uuid>,
    pub department_id: Option<Uuid>,
    pub permission: McpPermission,
}

// Delegation passes on access the delegator already holds; only org-wide MCP admins may unlock a
// restricted server or change what someone else's rule decides for the same people, so a delegator
// can neither lift another person's deny nor deny someone another person granted.
async fn ensure_delegation_allowed<C: ConnectionTrait>(
    db: &C,
    actor_id: Uuid,
    server: &mcp_servers::Model,
    rule: &AccessRuleChange,
) -> Result<(), AuthError> {
    let ctx = build_access_context(db, actor_id)
        .await
        .map_err(|_| AuthError::DbTimeout)?;
    if ctx.is_admin {
        return Ok(());
    }
    let rules = load_server_rules(db, &[server.id])
        .await
        .map_err(|_| AuthError::DbTimeout)?;
    let held = resolve_server_access_with_rules(db, &ctx, server, &rules)
        .await
        .map_err(|_| AuthError::DbTimeout)?;
    if !delegation_within_ceiling(held.permission, rule.permission) {
        return Err(AuthError::PermissionDenied);
    }
    let others: Vec<_> = rules
        .into_iter()
        .filter(|existing| existing.created_by != Some(actor_id))
        .collect();
    if overrides_another_creator(db, rule, &others).await? {
        Err(AuthError::PermissionDenied)
    } else {
        Ok(())
    }
}

// What other people's rules decide for the rule's target, as the resolver would apply them: a
// user rule is checked against that user's own department and roles; a department rule against a
// member of that department, plus role rules, which a department rule outranks for its members.
async fn overrides_another_creator<C: ConnectionTrait>(
    db: &C,
    rule: &AccessRuleChange,
    others: &[mcp_access_policies::Model],
) -> Result<bool, AuthError> {
    let target = match rule.access_type {
        McpAccessType::Role => return Ok(false),
        McpAccessType::User => {
            build_access_context(db, rule.user_id.ok_or(AuthError::ResourceNotFound)?)
                .await
                .map_err(|_| AuthError::DbTimeout)?
        }
        McpAccessType::Department => {
            if others.iter().any(|existing| {
                existing.access_type == McpAccessType::Role
                    && existing.permission != rule.permission
            }) {
                return Ok(true);
            }
            let department_id = rule.department_id.ok_or(AuthError::ResourceNotFound)?;
            let (path, depth) = department_path(db, department_id)
                .await
                .map_err(|_| AuthError::DbTimeout)?
                .ok_or(AuthError::ResourceNotFound)?;
            McpAccessContext {
                user_id: Uuid::nil(),
                department_id: Some(department_id),
                department_path: Some(path),
                department_depth: Some(depth),
                role_ids: HashSet::new(),
                role_names: HashSet::new(),
                is_admin: false,
            }
        }
    };
    let resolver = McpAccessResolver::load(db, &target, others)
        .await
        .map_err(|_| AuthError::DbTimeout)?;
    Ok(
        resolve_access_from_rules(&target, others, &resolver.departments)
            .is_some_and(|decided| decided.permission != rule.permission),
    )
}

impl AccessRuleChange {
    fn of(rule: &mcp_access_policies::Model) -> Self {
        Self {
            access_type: rule.access_type,
            user_id: rule.user_id,
            department_id: rule.department_id,
            permission: rule.permission,
        }
    }

    // The right a caller needs to add or remove this server rule: org-wide MCP admin for role rules,
    // delegate rights over the target's current department otherwise. Callers check it before
    // queueing on the server row and again on the locked transaction, where a target user's
    // department is read afresh.
    pub async fn ensure_authorized<C: ConnectionTrait>(
        &self,
        db: &C,
        actor_id: Uuid,
        server_id: Uuid,
    ) -> Result<(), AuthError> {
        let (permission, department_scope) = match self.access_type {
            McpAccessType::Role => (PERMISSION_MCP_ADMIN, None),
            McpAccessType::Department => (PERMISSION_MCP_DELEGATE, self.department_id),
            McpAccessType::User => (
                PERMISSION_MCP_DELEGATE,
                users::Entity::find_by_id(self.user_id.ok_or(AuthError::ResourceNotFound)?)
                    .one(db)
                    .await
                    .map_err(|_| AuthError::DbTimeout)?
                    .ok_or(AuthError::ResourceNotFound)?
                    .department_id,
            ),
        };
        AuthorizationService::new(db)
            .ensure_permission(
                actor_id,
                permission,
                department_scope,
                PermissionScopeMode::RequireOrgWide,
                Some(server_id),
            )
            .await
    }
}

// Rule changes for one server queue on its row, the same lock replace_server_access takes, and the
// caller's rights and a delegator's ceiling are checked on that locked transaction: a revocation or a
// rule someone else commits while this one waits is seen instead of being outrun by the insert.
pub async fn insert_server_rule(
    db: &DatabaseConnection,
    actor_id: Uuid,
    server_id: Uuid,
    change: &AccessRuleChange,
    rule: mcp_access_policies::ActiveModel,
) -> Result<mcp_access_policies::Model, AuthError> {
    let txn = db.begin().await.map_err(|_| AuthError::DbTimeout)?;
    let server = mcp_servers::Entity::find_by_id(server_id)
        .lock_exclusive()
        .one(&txn)
        .await
        .map_err(|_| AuthError::DbTimeout)?
        .ok_or(AuthError::ResourceNotFound)?;
    change.ensure_authorized(&txn, actor_id, server_id).await?;
    if change.access_type != McpAccessType::Role {
        ensure_delegation_allowed(&txn, actor_id, &server, change).await?;
    }
    let inserted = rule.insert(&txn).await.map_err(|e| {
        eprintln!("mcp rule insert error: {e}");
        AuthError::DbTimeout
    })?;
    txn.commit().await.map_err(|_| AuthError::DbTimeout)?;
    Ok(inserted)
}

// Deletes one server rule on the locked server row, like insert_server_rule: the caller's right to
// manage the rule's target, and that only an admin or the rule's creator may remove it, are checked
// on that transaction. Returns the deleted rule.
pub async fn delete_server_rule(
    db: &DatabaseConnection,
    actor_id: Uuid,
    server_id: Uuid,
    rule_id: Uuid,
) -> Result<mcp_access_policies::Model, AuthError> {
    // Refuse callers without the right before they queue on the server row.
    let unlocked = server_rule(db, server_id, rule_id).await?;
    AccessRuleChange::of(&unlocked)
        .ensure_authorized(db, actor_id, server_id)
        .await?;
    let txn = db.begin().await.map_err(|_| AuthError::DbTimeout)?;
    mcp_servers::Entity::find_by_id(server_id)
        .lock_exclusive()
        .one(&txn)
        .await
        .map_err(|_| AuthError::DbTimeout)?
        .ok_or(AuthError::ResourceNotFound)?;
    let rule = server_rule(&txn, server_id, rule_id).await?;
    AccessRuleChange::of(&rule)
        .ensure_authorized(&txn, actor_id, server_id)
        .await?;
    if rule.access_type != McpAccessType::Role {
        ensure_rule_removal_allowed(&txn, actor_id, &rule).await?;
    }
    mcp_access_policies::Entity::delete_by_id(rule_id)
        .exec(&txn)
        .await
        .map_err(|e| {
            eprintln!("mcp rule delete error: {e}");
            AuthError::DbTimeout
        })?;
    txn.commit().await.map_err(|_| AuthError::DbTimeout)?;
    Ok(rule)
}

async fn server_rule<C: ConnectionTrait>(
    db: &C,
    server_id: Uuid,
    rule_id: Uuid,
) -> Result<mcp_access_policies::Model, AuthError> {
    mcp_access_policies::Entity::find_by_id(rule_id)
        .one(db)
        .await
        .map_err(|_| AuthError::DbTimeout)?
        .filter(|rule| {
            rule.target_type == McpAccessTarget::Server && rule.server_id == Some(server_id)
        })
        .ok_or(AuthError::ResourceNotFound)
}

// Role-wide rules reach every department, so they stay with org-wide MCP admins like the server rules.
pub async fn ensure_rule_types_allowed(
    db: &DatabaseConnection,
    actor_id: Uuid,
    access_types: &[McpAccessType],
) -> Result<(), AuthError> {
    if !access_types.contains(&McpAccessType::Role) {
        return Ok(());
    }
    AuthorizationService::new(db)
        .ensure_permission(
            actor_id,
            PERMISSION_MCP_ADMIN,
            None,
            PermissionScopeMode::RequireOrgWide,
            None,
        )
        .await
}

async fn ensure_rule_removal_allowed<C: ConnectionTrait>(
    db: &C,
    actor_id: Uuid,
    rule: &mcp_access_policies::Model,
) -> Result<(), AuthError> {
    let ctx = build_access_context(db, actor_id)
        .await
        .map_err(|_| AuthError::DbTimeout)?;
    if ctx.is_admin || rule.created_by == Some(actor_id) {
        Ok(())
    } else {
        Err(AuthError::PermissionDenied)
    }
}

pub struct ToolAccessChange {
    pub tool_id: Uuid,
    pub inherit_from_server: Option<bool>,
    pub rules: Vec<McpAccessRuleInput>,
}

// Tool rules follow the server rules' guards: a delegator cannot grant above its own access to the
// server (turning inheritance off must not lift that ceiling), and only an admin or a rule's creator
// may remove a rule. Every change locks its tool rows first and is authorized and applied in that one
// transaction, so a rule committed concurrently is either seen by the check or written afterwards.
// With server_id, every tool must belong to that server; any unknown tool rejects the whole request.
pub async fn replace_tool_access(
    db: &DatabaseConnection,
    actor_id: Uuid,
    server_id: Option<Uuid>,
    changes: Vec<ToolAccessChange>,
) -> Result<Vec<(mcp_tools::Model, bool)>, AuthError> {
    let mut ids: Vec<Uuid> = changes.iter().map(|change| change.tool_id).collect();
    ids.sort();
    ids.dedup();
    if ids.len() != changes.len() {
        return Err(AuthError::InvalidRequest { field: "tools" });
    }
    let mut role_ids = Vec::with_capacity(changes.len());
    for change in &changes {
        let mut resolved = Vec::with_capacity(change.rules.len());
        for rule in &change.rules {
            let (role_id, _) =
                resolve_role_reference(db, rule.access_type, rule.role_id, rule.role_name.clone())
                    .await?;
            resolved.push(role_id);
        }
        role_ids.push(resolved);
    }

    let txn = db.begin().await.map_err(|_| AuthError::DbTimeout)?;
    let tools: HashMap<Uuid, mcp_tools::Model> = mcp_tools::Entity::find()
        .filter(mcp_tools::Column::Id.is_in(ids.iter().copied()))
        .order_by_asc(mcp_tools::Column::Id)
        .lock_exclusive()
        .all(&txn)
        .await
        .map_err(|_| AuthError::DbTimeout)?
        .into_iter()
        .map(|tool| (tool.id, tool))
        .collect();
    if tools.len() != ids.len()
        || server_id.is_some_and(|server| tools.values().any(|tool| tool.server_id != server))
    {
        return Err(AuthError::ResourceNotFound);
    }
    // Read permissions after any lock wait, through this connection: pre-reading permits revoked
    // grants, and returning to the pool while holding locks can exhaust every connection.
    let ctx = build_access_context(&txn, actor_id)
        .await
        .map_err(|_| AuthError::DbTimeout)?;
    if !ctx.is_admin {
        AuthorizationService::new(&txn)
            .ensure_permission(
                actor_id,
                PERMISSION_MCP_DELEGATE,
                None,
                PermissionScopeMode::RequireOrgWide,
                None,
            )
            .await?;
        let server_ids: Vec<_> = tools
            .values()
            .map(|tool| tool.server_id)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let servers = mcp_servers::Entity::find()
            .filter(mcp_servers::Column::Id.is_in(server_ids.iter().copied()))
            .all(&txn)
            .await
            .map_err(|_| AuthError::DbTimeout)?;
        let rules = load_server_rules(&txn, &server_ids)
            .await
            .map_err(|_| AuthError::DbTimeout)?;
        let mut held = HashMap::new();
        for server in &servers {
            let server_rules: Vec<_> = rules
                .iter()
                .filter(|rule| rule.server_id == Some(server.id))
                .cloned()
                .collect();
            let access = resolve_server_access_with_rules(&txn, &ctx, server, &server_rules)
                .await
                .map_err(|_| AuthError::DbTimeout)?;
            held.insert(server.id, access.permission);
        }
        for change in &changes {
            let tool = &tools[&change.tool_id];
            let ceiling = held
                .get(&tool.server_id)
                .copied()
                .ok_or(AuthError::ResourceNotFound)?;
            if change.rules.iter().any(|rule| {
                rule.access_type == McpAccessType::Role
                    || !delegation_within_ceiling(ceiling, rule.permission)
            }) {
                return Err(AuthError::PermissionDenied);
            }
            // A tool that stops inheriting ignores every server rule, so a delegator may not turn
            // inheritance off over someone else's server rules, nor add a tool rule that changes
            // what such a rule decides for its target.
            let others: Vec<_> = rules
                .iter()
                .filter(|rule| {
                    rule.server_id == Some(tool.server_id) && rule.created_by != Some(actor_id)
                })
                .cloned()
                .collect();
            if tool.inherit_access_from_server
                && change.inherit_from_server == Some(false)
                && !others.is_empty()
            {
                return Err(AuthError::PermissionDenied);
            }
            for rule in &change.rules {
                let delegated = AccessRuleChange {
                    access_type: rule.access_type,
                    user_id: rule.user_id,
                    department_id: rule.department_id,
                    permission: rule.permission,
                };
                if overrides_another_creator(&txn, &delegated, &others).await? {
                    return Err(AuthError::PermissionDenied);
                }
            }
        }
        let existing = mcp_access_policies::Entity::find()
            .filter(mcp_access_policies::Column::TargetType.eq(McpAccessTarget::Tool))
            .filter(mcp_access_policies::Column::ToolId.is_in(ids.iter().copied()))
            .all(&txn)
            .await
            .map_err(|_| AuthError::DbTimeout)?;
        if existing
            .iter()
            .any(|rule| rule.created_by != Some(actor_id))
        {
            return Err(AuthError::PermissionDenied);
        }
    }

    let mut applied = Vec::with_capacity(changes.len());
    for (change, role_ids) in changes.into_iter().zip(role_ids) {
        let tool = tools[&change.tool_id].clone();
        let inherit = change
            .inherit_from_server
            .unwrap_or(tool.inherit_access_from_server);
        let mut active: mcp_tools::ActiveModel = tool.clone().into();
        active.inherit_access_from_server = Set(inherit);
        active
            .update(&txn)
            .await
            .map_err(|_| AuthError::DbTimeout)?;
        mcp_access_policies::Entity::delete_many()
            .filter(mcp_access_policies::Column::TargetType.eq(McpAccessTarget::Tool))
            .filter(mcp_access_policies::Column::ToolId.eq(tool.id))
            .exec(&txn)
            .await
            .map_err(|_| AuthError::DbTimeout)?;
        for (rule, role_id) in change.rules.iter().zip(role_ids) {
            mcp_access_policies::ActiveModel {
                id: Set(Uuid::new_v4()),
                target_type: Set(McpAccessTarget::Tool),
                server_id: Set(Some(tool.server_id)),
                tool_id: Set(Some(tool.id)),
                access_type: Set(rule.access_type),
                permission: Set(rule.permission),
                role_id: Set(role_id),
                role_name: Set(None),
                department_id: Set(rule.department_id),
                user_id: Set(rule.user_id),
                inherit_departments: Set(rule.inherit_departments.unwrap_or(true)),
                inherit_from_server: Set(None),
                created_at: Set(chrono::Utc::now()),
                created_by: Set(Some(actor_id)),
            }
            .insert(&txn)
            .await
            .map_err(|_| AuthError::ServiceTemporarilyUnavailable)?;
        }
        applied.push((tool, inherit));
    }
    txn.commit().await.map_err(|_| AuthError::DbTimeout)?;
    Ok(applied)
}

pub async fn load_server_rules<C: ConnectionTrait>(
    db: &C,
    server_ids: &[Uuid],
) -> Result<Vec<mcp_access_policies::Model>, AppError> {
    if server_ids.is_empty() {
        return Ok(Vec::new());
    }
    mcp_access_policies::Entity::find()
        .filter(mcp_access_policies::Column::TargetType.eq(McpAccessTarget::Server))
        .filter(mcp_access_policies::Column::ServerId.is_in(server_ids.iter().copied()))
        .all(db)
        .await
        .map_err(|e| {
            eprintln!("mcp server rules lookup error: {e}");
            AppError::DbTimeout
        })
}

pub async fn load_tool_rules(
    db: &sea_orm::DatabaseConnection,
    tool_ids: &[Uuid],
) -> Result<Vec<mcp_access_policies::Model>, AppError> {
    if tool_ids.is_empty() {
        return Ok(Vec::new());
    }
    mcp_access_policies::Entity::find()
        .filter(mcp_access_policies::Column::TargetType.eq(McpAccessTarget::Tool))
        .filter(mcp_access_policies::Column::ToolId.is_in(tool_ids.iter().copied()))
        .all(db)
        .await
        .map_err(|e| {
            eprintln!("mcp tool rules lookup error: {e}");
            AppError::DbTimeout
        })
}

fn resolve_access_from_rules(
    ctx: &McpAccessContext,
    rules: &[mcp_access_policies::Model],
    dept_lookup: &HashMap<Uuid, DepartmentPath>,
) -> Option<ResolvedAccess> {
    if let Some(rule) = rules
        .iter()
        .filter(|rule| rule.access_type == McpAccessType::User)
        .filter(|rule| rule.user_id == Some(ctx.user_id))
        .max_by_key(|rule| rule.created_at)
    {
        return Some(ResolvedAccess {
            permission: rule.permission,
            resolved_via: McpResolvedVia::UserRule,
            priority: 300,
            decided_by: rule.created_by,
        });
    }

    if let (Some(user_dept_id), Some(user_path), Some(user_depth)) = (
        ctx.department_id,
        ctx.department_path.as_ref(),
        ctx.department_depth,
    ) {
        let dept_rules: Vec<&mcp_access_policies::Model> = rules
            .iter()
            .filter(|rule| rule.access_type == McpAccessType::Department)
            .filter(|rule| rule.department_id.is_some())
            .collect();
        if !dept_rules.is_empty() {
            let mut best_rule: Option<(&mcp_access_policies::Model, i32)> = None;
            for rule in dept_rules {
                let Some(dept_id) = rule.department_id else {
                    continue;
                };
                let Some(DepartmentPath { path, depth, .. }) = dept_lookup.get(&dept_id) else {
                    continue;
                };
                let is_direct = dept_id == user_dept_id;
                if is_direct || (rule.inherit_departments && is_path_within_scope(path, user_path))
                {
                    // The deepest department wins; between rules for the same department the
                    // newest wins, as for user rules, so the outcome never depends on row order.
                    let replaces = best_rule.is_none_or(|(current, current_depth)| {
                        *depth > current_depth
                            || (*depth == current_depth
                                && (rule.created_at, rule.id) > (current.created_at, current.id))
                    });
                    if replaces {
                        best_rule = Some((rule, *depth));
                    }
                }
            }

            if let Some((rule, depth)) = best_rule {
                let depth_diff = (user_depth - depth).max(0);
                let resolved_via = if rule.department_id == Some(user_dept_id) {
                    McpResolvedVia::DepartmentRule
                } else {
                    McpResolvedVia::DepartmentInherited
                };
                return Some(ResolvedAccess {
                    permission: rule.permission,
                    resolved_via,
                    priority: 200 - depth_diff,
                    decided_by: rule.created_by,
                });
            }
        }
    }

    if !ctx.role_ids.is_empty() || !ctx.role_names.is_empty() {
        let mut saw_denied = false;
        let mut saw_full = false;
        let mut saw_read_only = false;
        for rule in rules
            .iter()
            .filter(|rule| rule.access_type == McpAccessType::Role)
        {
            if let Some(role_id) = rule.role_id {
                if !ctx.role_ids.contains(&role_id) {
                    continue;
                }
            } else if let Some(role_name) = rule.role_name.as_ref() {
                if !ctx.role_names.contains(role_name) {
                    continue;
                }
            } else {
                continue;
            }
            match rule.permission {
                McpPermission::Denied => saw_denied = true,
                McpPermission::Full => saw_full = true,
                McpPermission::ReadOnly => saw_read_only = true,
            }
        }
        if saw_denied || saw_full || saw_read_only {
            let permission = if saw_denied {
                McpPermission::Denied
            } else if saw_full {
                McpPermission::Full
            } else {
                McpPermission::ReadOnly
            };
            return Some(ResolvedAccess {
                permission,
                resolved_via: McpResolvedVia::RoleRule,
                priority: 100,
                decided_by: None,
            });
        }
    }

    None
}

pub async fn resolve_server_access_with_rules<C: ConnectionTrait>(
    db: &C,
    ctx: &McpAccessContext,
    server: &mcp_servers::Model,
    rules: &[mcp_access_policies::Model],
) -> Result<ResolvedAccess, AppError> {
    Ok(McpAccessResolver::load(db, ctx, rules)
        .await?
        .server(server, rules))
}

pub async fn resolve_tool_access_with_rules(
    db: &sea_orm::DatabaseConnection,
    ctx: &McpAccessContext,
    tool: &mcp_tools::Model,
    server_access: &ResolvedAccess,
    rules: &[mcp_access_policies::Model],
) -> Result<ResolvedAccess, AppError> {
    let load_rules = if tool.inherit_access_from_server {
        &[][..]
    } else {
        rules
    };
    Ok(McpAccessResolver::load(db, ctx, load_rules)
        .await?
        .tool(tool, server_access, rules))
}

pub async fn resolve_role_reference<C: ConnectionTrait>(
    db: &C,
    access_type: mcp_access_policies::McpAccessType,
    role_id: Option<Uuid>,
    role_name: Option<String>,
) -> Result<(Option<Uuid>, Option<String>), AuthError> {
    if access_type != mcp_access_policies::McpAccessType::Role {
        return Ok((None, None));
    }

    if let Some(role_id) = role_id {
        let role = roles::Entity::find_by_id(role_id)
            .one(db)
            .await
            .map_err(|e| {
                eprintln!("role lookup error: {e}");
                AuthError::DbTimeout
            })?
            .ok_or(AuthError::ResourceNotFound)?;
        return Ok((Some(role.id), Some(role.name)));
    }

    if let Some(role_name) = role_name {
        let role = roles::Entity::find()
            .filter(roles::Column::Name.eq(role_name))
            .one(db)
            .await
            .map_err(|e| {
                eprintln!("role lookup error: {e}");
                AuthError::DbTimeout
            })?
            .ok_or(AuthError::ResourceNotFound)?;
        return Ok((Some(role.id), Some(role.name)));
    }

    Err(AuthError::ResourceNotFound)
}

pub async fn replace_server_access(
    db: &DatabaseConnection,
    actor: Uuid,
    server_id: Uuid,
    request: McpServerAccessUpdate,
) -> Result<(), AuthError> {
    AuthorizationService::new(db)
        .ensure_permission(
            actor,
            PERMISSION_MCP_ADMIN,
            None,
            PermissionScopeMode::RequireOrgWide,
            Some(server_id),
        )
        .await?;
    let txn = db.begin().await.map_err(|_| AuthError::DbTimeout)?;
    let server = mcp_servers::Entity::find_by_id(server_id)
        .lock_exclusive()
        .one(&txn)
        .await
        .map_err(|_| AuthError::DbTimeout)?
        .ok_or(AuthError::ResourceNotFound)?;
    AuthorizationService::new(&txn)
        .ensure_permission(
            actor,
            PERMISSION_MCP_ADMIN,
            None,
            PermissionScopeMode::RequireOrgWide,
            Some(server_id),
        )
        .await?;
    let mut replacements = Vec::new();
    if let Some(rules) = request.rules.as_ref() {
        for rule in rules {
            let (role_id, _) = resolve_role_reference(
                &txn,
                rule.access_type,
                rule.role_id,
                rule.role_name.clone(),
            )
            .await?;
            let target_exists = match rule.access_type {
                McpAccessType::Role => role_id.is_some(),
                McpAccessType::User => match rule.user_id {
                    Some(id) => users::Entity::find_by_id(id)
                        .one(&txn)
                        .await
                        .map_err(|_| AuthError::DbTimeout)?
                        .is_some(),
                    None => false,
                },
                McpAccessType::Department => match rule.department_id {
                    Some(id) => departments::Entity::find_by_id(id)
                        .select_only()
                        .column(departments::Column::Id)
                        .into_tuple::<Uuid>()
                        .one(&txn)
                        .await
                        .map_err(|_| AuthError::DbTimeout)?
                        .is_some(),
                    None => false,
                },
            };
            if !target_exists {
                return Err(AuthError::ResourceNotFound);
            }
            replacements.push(mcp_access_policies::ActiveModel {
                id: Set(Uuid::new_v4()),
                target_type: Set(McpAccessTarget::Server),
                server_id: Set(Some(server_id)),
                tool_id: Set(None),
                access_type: Set(rule.access_type),
                permission: Set(rule.permission),
                role_id: Set(role_id),
                role_name: Set(None),
                department_id: Set(rule.department_id),
                user_id: Set(rule.user_id),
                inherit_departments: Set(rule.access_type != McpAccessType::Department
                    || rule.inherit_departments.unwrap_or(true)),
                inherit_from_server: Set(None),
                created_at: Set(chrono::Utc::now()),
                created_by: Set(Some(actor)),
            });
        }
    }
    if let Some(default_access) = request.default_access {
        let mut active: mcp_servers::ActiveModel = server.into();
        active.default_access = Set(default_access);
        active.updated_at = Set(chrono::Utc::now());
        active
            .update(&txn)
            .await
            .map_err(|_| AuthError::DbTimeout)?;
    }
    // An omitted rules field is a partial update, not an instruction to remove every deny.
    if request.rules.is_some() {
        mcp_access_policies::Entity::delete_many()
            .filter(mcp_access_policies::Column::TargetType.eq(McpAccessTarget::Server))
            .filter(mcp_access_policies::Column::ServerId.eq(server_id))
            .exec(&txn)
            .await
            .map_err(|_| AuthError::DbTimeout)?;
        for rule in replacements {
            rule.insert(&txn).await.map_err(|_| AuthError::DbTimeout)?;
        }
    }
    txn.commit().await.map_err(|_| AuthError::DbTimeout)?;
    // Cached /me snapshots include MCP access; a stale snapshot only affects display, not enforcement.
    let _ = AuthorizationService::new(db)
        .recompute_effective_permissions_for_all_users()
        .await;
    Ok(())
}

// --- "Always allow in this chat" grants for write steps ---

// True when the user has already told this chat to always allow this server's tool, so the write
// step runs without asking again.
pub async fn chat_allows_tool(
    db: &DatabaseConnection,
    conversation_id: Uuid,
    user_id: Uuid,
    server_id: Uuid,
    tool_name: &str,
) -> bool {
    match mcp_tool_chat_grants::Entity::find()
        .filter(mcp_tool_chat_grants::Column::ConversationId.eq(conversation_id))
        .filter(mcp_tool_chat_grants::Column::UserId.eq(user_id))
        .filter(mcp_tool_chat_grants::Column::ServerId.eq(server_id))
        .filter(mcp_tool_chat_grants::Column::ToolName.eq(tool_name))
        .one(db)
        .await
    {
        Ok(found) => found.is_some(),
        Err(error) => {
            eprintln!("mcp tool chat grant lookup error: {error}");
            false
        }
    }
}

// Records "always allow in this chat" for a server's tool. Idempotent and best-effort: a duplicate
// (guarded by the unique index) or a write error is logged and swallowed, never failing the stream.
pub async fn grant_tool_for_chat(
    db: &DatabaseConnection,
    conversation_id: Uuid,
    user_id: Uuid,
    server_id: Uuid,
    tool_name: &str,
) {
    if chat_allows_tool(db, conversation_id, user_id, server_id, tool_name).await {
        return;
    }
    let grant = mcp_tool_chat_grants::ActiveModel {
        id: Set(Uuid::new_v4()),
        conversation_id: Set(conversation_id),
        user_id: Set(user_id),
        server_id: Set(server_id),
        tool_name: Set(tool_name.to_string()),
        created_at: Set(chrono::Utc::now()),
    };
    if let Err(error) = grant.insert(db).await {
        eprintln!("mcp tool chat grant insert error: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Utc};

    enum QueuedRevocation {
        ServerAccess,
        AdminRole,
    }

    async fn assert_queued_revocation_is_respected(revocation: QueuedRevocation) {
        use sea_orm::{ConnectOptions, Database, Statement};
        let url = std::env::var("GRENGIN_SECURITY_TEST_DATABASE_URL").expect("test database URL");
        assert!(
            url.contains("/grengin_security_test"),
            "refusing a non-test database"
        );
        let db = Database::connect(&url).await.expect("fixture database");
        let (actor, creator, server, tool) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        db.execute_unprepared(&format!(
            r#"INSERT INTO users (id, status, email, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt")
                 VALUES ('{actor}', 'active', 'queued-{actor}@example.invalid', true, false, now(), now(), now()),
                        ('{creator}', 'active', 'queued-{creator}@example.invalid', true, false, now(), now(), now());
               INSERT INTO mcp_servers (id, name, "transportType", "connectionConfig", enabled, "toolCount", "defaultAccess", "createdAt", "updatedAt")
                 VALUES ('{server}', 'Queued revocation fixture', 'http', '{{}}', true, 1, 'all_users', now(), now());
               INSERT INTO mcp_tools (id, "serverId", "serverName", name, "originalName", "inputSchema", parameters, enabled, "isReadOnly", "inheritAccessFromServer", "createdAt", "updatedAt")
                 VALUES ('{tool}', '{server}', 'Queued revocation fixture', 'queued_tool', 'queued_tool', '{{}}', '{{}}', true, false, true, now(), now());"#
        )).await.expect("fixture rows");
        let (delegate_role, _) = grant_delegate_role(&db, actor).await;
        if matches!(revocation, QueuedRevocation::AdminRole) {
            let role = roles::Entity::find()
                .filter(roles::Column::Name.eq("Super Admin"))
                .one(&db)
                .await
                .unwrap()
                .expect("seeded Super Admin role");
            db.execute_unprepared(&format!(
                r#"INSERT INTO user_role_assignments (id, "userId", "roleId", "scopeDepartmentId", "assignedBy", "createdAt", "updatedAt")
                     VALUES ('{}', '{actor}', '{}', NULL, '{creator}', now(), now());
                   INSERT INTO mcp_access_policies (id, "targetType", "serverId", "toolId", "accessType", permission, "userId", "inheritDepartments", "createdAt", "createdBy")
                     VALUES ('{}', 'tool', '{server}', '{tool}', 'user', 'read_only', '{creator}', true, now(), '{creator}');"#,
                Uuid::new_v4(), role.id, Uuid::new_v4()
            )).await.expect("admin role and protected rule");
        }
        let initial_context = build_access_context(&db, actor)
            .await
            .expect("initial access context");
        assert_eq!(
            initial_context.is_admin,
            matches!(revocation, QueuedRevocation::AdminRole)
        );
        let holder = db.begin().await.expect("holder transaction");
        holder
            .execute_unprepared(&format!(
                "SELECT id FROM mcp_tools WHERE id = '{tool}' FOR UPDATE"
            ))
            .await
            .expect("hold tool");
        let mut options = ConnectOptions::new(url);
        options
            .max_connections(1)
            .min_connections(0)
            .sqlx_logging(false);
        let pool = Database::connect(options)
            .await
            .expect("single-connection pool");
        let pid: i32 = pool
            .query_one(Statement::from_string(
                pool.get_database_backend(),
                "SELECT pg_backend_pid() AS pid".to_owned(),
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "pid")
            .unwrap();
        let rules = if matches!(revocation, QueuedRevocation::ServerAccess) {
            vec![McpAccessRuleInput {
                access_type: McpAccessType::User,
                role_id: None,
                role_name: None,
                department_id: None,
                user_id: Some(actor),
                permission: McpPermission::Full,
                inherit_departments: None,
            }]
        } else {
            Vec::new()
        };
        let replacing = tokio::spawn(async move {
            replace_tool_access(
                &pool,
                actor,
                None,
                vec![ToolAccessChange {
                    tool_id: tool,
                    inherit_from_server: Some(false),
                    rules,
                }],
            )
            .await
        });
        let mut waiting = false;
        for _ in 0..250 {
            // PostgreSQL's lock-wait state makes this interleaving independent of task scheduling.
            let row = db.query_one(Statement::from_sql_and_values(db.get_database_backend(), "SELECT COALESCE(wait_event_type = 'Lock', false) AS waiting FROM pg_stat_activity WHERE pid = $1", [pid.into()])).await.unwrap().unwrap();
            if row.try_get::<bool>("", "waiting").unwrap() {
                waiting = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(waiting, "replacement must reach the blocked tool lock");
        match revocation {
            QueuedRevocation::ServerAccess => {
                db.execute_unprepared(&format!(
                    "UPDATE mcp_servers SET \"defaultAccess\" = 'admin_only' WHERE id = '{server}'"
                ))
                .await
                .expect("revoke server access");
            }
            QueuedRevocation::AdminRole => {
                db.execute_unprepared(&format!(
                    "DELETE FROM user_role_assignments WHERE \"userId\" = '{actor}' AND \"roleId\" <> '{delegate_role}'"
                ))
                .await
                .expect("revoke admin role");
            }
        }
        holder.commit().await.expect("release tool lock");
        let result = tokio::time::timeout(std::time::Duration::from_secs(10), replacing)
            .await
            .expect("no pool stall")
            .expect("replacement task");
        let kept = mcp_access_policies::Entity::find()
            .filter(mcp_access_policies::Column::ToolId.eq(tool))
            .all(&db)
            .await
            .unwrap();
        let unchanged = mcp_tools::Entity::find_by_id(tool)
            .one(&db)
            .await
            .unwrap()
            .unwrap()
            .inherit_access_from_server;
        db.execute_unprepared(&format!(
            "DELETE FROM mcp_access_policies WHERE \"toolId\" = '{tool}'; DELETE FROM mcp_tools WHERE id = '{tool}'; DELETE FROM mcp_servers WHERE id = '{server}'; \
             DELETE FROM user_role_assignments WHERE \"roleId\" = '{delegate_role}'; DELETE FROM role_permissions WHERE \"roleId\" = '{delegate_role}'; DELETE FROM roles WHERE id = '{delegate_role}'; \
             DELETE FROM users WHERE id IN ('{actor}', '{creator}')"
        )).await.expect("cleanup");
        assert!(
            matches!(result, Err(AuthError::PermissionDenied)),
            "{:?}",
            result.map(|_| ())
        );
        assert!(
            unchanged,
            "a refused replacement must not disable inheritance"
        );
        match revocation {
            QueuedRevocation::ServerAccess => {
                assert!(kept.is_empty(), "a revoked delegator cannot add a grant")
            }
            QueuedRevocation::AdminRole => {
                assert_eq!(kept.len(), 1, "the protected rule must survive");
                assert_eq!(kept[0].created_by, Some(creator));
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn server_access_revoked_while_waiting_cannot_be_delegated() {
        assert_queued_revocation_is_respected(QueuedRevocation::ServerAccess).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn admin_revoked_while_waiting_cannot_remove_another_creators_rules() {
        assert_queued_revocation_is_respected(QueuedRevocation::AdminRole).await;
    }

    #[tokio::test]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn delegators_cannot_change_what_another_persons_rule_decides() {
        use sea_orm::{ConnectionTrait, Database};
        let url = std::env::var("GRENGIN_SECURITY_TEST_DATABASE_URL").expect("test database URL");
        assert!(
            url.contains("/grengin_security_test"),
            "refusing a non-test database"
        );
        let db = Database::connect(&url).await.expect("test database");
        let [
            creator,
            delegator,
            denied,
            free,
            member,
            server,
            parent,
            child,
        ] = std::array::from_fn(|_| Uuid::new_v4());
        let (parent_path, child_path) = (
            format!("d{}", parent.simple()),
            format!("d{}.d{}", parent.simple(), child.simple()),
        );
        db.execute_unprepared(&format!(
            r#"INSERT INTO departments (id, name, path, depth, "parentId", "createdAt", "updatedAt")
                 VALUES ('{parent}', 'delegation-parent', '{parent_path}', 0, NULL, now(), now()),
                        ('{child}', 'delegation-child', '{child_path}', 1, '{parent}', now(), now());
               INSERT INTO users (id, status, email, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt", "departmentId")
                 VALUES ('{creator}', 'active', 'c-{creator}@example.invalid', true, false, now(), now(), now(), NULL),
                        ('{delegator}', 'active', 'd-{delegator}@example.invalid', true, false, now(), now(), now(), NULL),
                        ('{denied}', 'active', 'x-{denied}@example.invalid', true, false, now(), now(), now(), NULL),
                        ('{free}', 'active', 'f-{free}@example.invalid', true, false, now(), now(), now(), NULL),
                        ('{member}', 'active', 'm-{member}@example.invalid', true, false, now(), now(), now(), '{child}');
               INSERT INTO mcp_servers (id, name, "transportType", "connectionConfig", enabled, "toolCount", "defaultAccess", "createdAt", "updatedAt")
                 VALUES ('{server}', 'Delegation fixture', 'http', '{{}}', true, 0, 'all_users', now(), now());
               INSERT INTO mcp_access_policies (id, "targetType", "serverId", "accessType", permission, "userId", "departmentId", "inheritDepartments", "createdAt", "createdBy")
                 VALUES ('{}', 'server', '{server}', 'user', 'denied', '{denied}', NULL, true, now(), '{creator}'),
                        ('{}', 'server', '{server}', 'department', 'denied', NULL, '{parent}', true, now(), '{creator}'),
                        ('{}', 'server', '{server}', 'user', 'read_only', '{free}', NULL, true, now(), '{delegator}');"#,
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4()
        ))
        .await
        .expect("fixture rows");
        let server_row = mcp_servers::Entity::find_by_id(server)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let user_rule = |user_id, permission| AccessRuleChange {
            access_type: McpAccessType::User,
            user_id: Some(user_id),
            department_id: None,
            permission,
        };
        let department_rule = |department_id, permission| AccessRuleChange {
            access_type: McpAccessType::Department,
            user_id: None,
            department_id: Some(department_id),
            permission,
        };
        let mut outcomes = Vec::new();
        for (case, rule) in [
            ("lift a user deny", user_rule(denied, McpPermission::Full)),
            (
                "lift an inherited department deny for a member",
                user_rule(member, McpPermission::Full),
            ),
            (
                "lift a department deny with a deeper department",
                department_rule(child, McpPermission::Full),
            ),
            (
                "repeat what the deny already decides",
                department_rule(child, McpPermission::Denied),
            ),
            (
                "change the delegator's own rule",
                user_rule(free, McpPermission::Full),
            ),
        ] {
            outcomes.push((
                case,
                ensure_delegation_allowed(&db, delegator, &server_row, &rule)
                    .await
                    .is_ok(),
            ));
        }
        db.execute_unprepared(&format!(
            r#"DELETE FROM mcp_access_policies WHERE "serverId" = '{server}'; DELETE FROM mcp_servers WHERE id = '{server}';
               DELETE FROM users WHERE id IN ('{creator}', '{delegator}', '{denied}', '{free}', '{member}');
               DELETE FROM departments WHERE id IN ('{child}', '{parent}');"#
        ))
        .await
        .expect("cleanup");
        assert_eq!(
            outcomes,
            [
                ("lift a user deny", false),
                ("lift an inherited department deny for a member", false),
                ("lift a department deny with a deeper department", false),
                ("repeat what the deny already decides", true),
                ("change the delegator's own rule", true),
            ]
        );
    }

    // Gives the user an org-wide custom role holding mcp_servers:delegate; returns the role and the
    // assignment so the caller can revoke and clean up.
    async fn grant_delegate_role(db: &DatabaseConnection, user: Uuid) -> (Uuid, Uuid) {
        use sea_orm::ConnectionTrait;
        let (role, assignment) = (Uuid::new_v4(), Uuid::new_v4());
        db.execute_unprepared(&format!(
            r#"INSERT INTO roles (id, name, "isSystem", "createdAt", "updatedAt")
                 VALUES ('{role}', 'mcp-delegate-{role}', false, now(), now());
               INSERT INTO role_permissions ("roleId", "permissionId")
                 SELECT '{role}', id FROM permissions WHERE domain = 'mcp_servers' AND action = 'delegate';
               INSERT INTO user_role_assignments (id, "userId", "roleId", "scopeDepartmentId", "assignedBy", "createdAt", "updatedAt")
                 VALUES ('{assignment}', '{user}', '{role}', NULL, '{user}', now(), now());"#
        ))
        .await
        .expect("delegate role");
        (role, assignment)
    }

    fn delegated_user_rule(
        server: Uuid,
        delegator: Uuid,
        target: Uuid,
    ) -> (AccessRuleChange, mcp_access_policies::ActiveModel) {
        (
            AccessRuleChange {
                access_type: McpAccessType::User,
                user_id: Some(target),
                department_id: None,
                permission: McpPermission::Full,
            },
            mcp_access_policies::ActiveModel {
                id: Set(Uuid::new_v4()),
                target_type: Set(McpAccessTarget::Server),
                server_id: Set(Some(server)),
                tool_id: Set(None),
                access_type: Set(McpAccessType::User),
                permission: Set(McpPermission::Full),
                role_id: Set(None),
                role_name: Set(None),
                department_id: Set(None),
                user_id: Set(Some(target)),
                inherit_departments: Set(true),
                inherit_from_server: Set(None),
                created_at: Set(Utc::now()),
                created_by: Set(Some(delegator)),
            },
        )
    }

    // Runs on the disposable security-test database: an admin's deny is committed while a
    // delegator's grant for the same user waits on the server row, and the grant must then be refused.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn a_deny_committed_while_a_delegated_grant_waits_is_not_overridden() {
        use sea_orm::{ConnectOptions, ConnectionTrait, Database, Statement, TransactionTrait};
        let url = std::env::var("GRENGIN_SECURITY_TEST_DATABASE_URL").expect("test database URL");
        assert!(
            url.contains("/grengin_security_test"),
            "refusing a non-test database"
        );
        let db = Database::connect(&url).await.expect("test database");
        let [creator, delegator, target, server] = std::array::from_fn(|_| Uuid::new_v4());
        db.execute_unprepared(&format!(
            r#"INSERT INTO users (id, status, email, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt")
                 VALUES ('{creator}', 'active', 'c-{creator}@example.invalid', true, false, now(), now(), now()),
                        ('{delegator}', 'active', 'd-{delegator}@example.invalid', true, false, now(), now(), now()),
                        ('{target}', 'active', 't-{target}@example.invalid', true, false, now(), now(), now());
               INSERT INTO mcp_servers (id, name, "transportType", "connectionConfig", enabled, "toolCount", "defaultAccess", "createdAt", "updatedAt")
                 VALUES ('{server}', 'Delegation race fixture', 'http', '{{}}', true, 0, 'all_users', now(), now());"#
        ))
        .await
        .expect("fixture rows");
        let (role, _) = grant_delegate_role(&db, delegator).await;

        let mut options = ConnectOptions::new(url);
        options
            .max_connections(1)
            .min_connections(0)
            .sqlx_logging(false);
        let pool = Database::connect(options)
            .await
            .expect("single-connection pool");
        let pid: i32 = pool
            .query_one(Statement::from_string(
                pool.get_database_backend(),
                "SELECT pg_backend_pid() AS pid".to_owned(),
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "pid")
            .unwrap();

        let admin = db.begin().await.expect("admin transaction");
        admin
            .execute_unprepared(&format!(
                r#"SELECT id FROM mcp_servers WHERE id = '{server}' FOR UPDATE;
                   INSERT INTO mcp_access_policies (id, "targetType", "serverId", "accessType", permission, "userId", "inheritDepartments", "createdAt", "createdBy")
                     VALUES ('{}', 'server', '{server}', 'user', 'denied', '{target}', true, now(), '{creator}');"#,
                Uuid::new_v4()
            ))
            .await
            .expect("admin deny under the server lock");
        let granting = tokio::spawn(async move {
            let (change, rule) = delegated_user_rule(server, delegator, target);
            insert_server_rule(&pool, delegator, server, &change, rule)
                .await
                .map(|_| ())
        });
        let mut waiting = false;
        for _ in 0..250 {
            // PostgreSQL's lock-wait state makes this interleaving independent of task scheduling.
            let row = db.query_one(Statement::from_sql_and_values(db.get_database_backend(), "SELECT COALESCE(wait_event_type = 'Lock', false) AS waiting FROM pg_stat_activity WHERE pid = $1", [pid.into()])).await.unwrap().unwrap();
            if row.try_get::<bool>("", "waiting").unwrap() {
                waiting = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(waiting, "the delegated grant must queue on the server row");
        admin.commit().await.expect("commit the admin deny");
        let result = tokio::time::timeout(std::time::Duration::from_secs(10), granting)
            .await
            .expect("the grant finishes")
            .expect("grant task");
        let delegated_rules = mcp_access_policies::Entity::find()
            .filter(mcp_access_policies::Column::ServerId.eq(server))
            .filter(mcp_access_policies::Column::CreatedBy.eq(delegator))
            .all(&db)
            .await
            .unwrap();
        db.execute_unprepared(&format!(
            r#"DELETE FROM mcp_access_policies WHERE "serverId" = '{server}'; DELETE FROM mcp_servers WHERE id = '{server}';
               DELETE FROM user_role_assignments WHERE "roleId" = '{role}'; DELETE FROM role_permissions WHERE "roleId" = '{role}';
               DELETE FROM roles WHERE id = '{role}'; DELETE FROM users WHERE id IN ('{creator}', '{delegator}', '{target}');"#
        ))
        .await
        .expect("cleanup");
        assert!(
            matches!(result, Err(AuthError::PermissionDenied)),
            "{result:?}"
        );
        assert!(
            delegated_rules.is_empty(),
            "a refused grant must not be inserted"
        );
    }

    // Runs on the disposable security-test database: the caller loses the right to delegate while
    // the rule waits on the server row, and the rule must then be refused.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn a_delegate_right_revoked_while_a_rule_waits_is_honoured() {
        use sea_orm::{ConnectOptions, ConnectionTrait, Database, Statement, TransactionTrait};
        let url = std::env::var("GRENGIN_SECURITY_TEST_DATABASE_URL").expect("test database URL");
        assert!(
            url.contains("/grengin_security_test"),
            "refusing a non-test database"
        );
        let db = Database::connect(&url).await.expect("test database");
        let [delegator, target, server] = std::array::from_fn(|_| Uuid::new_v4());
        db.execute_unprepared(&format!(
            r#"INSERT INTO users (id, status, email, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt")
                 VALUES ('{delegator}', 'active', 'd-{delegator}@example.invalid', true, false, now(), now(), now()),
                        ('{target}', 'active', 't-{target}@example.invalid', true, false, now(), now(), now());
               INSERT INTO mcp_servers (id, name, "transportType", "connectionConfig", enabled, "toolCount", "defaultAccess", "createdAt", "updatedAt")
                 VALUES ('{server}', 'Delegate revocation fixture', 'http', '{{}}', true, 0, 'all_users', now(), now());"#
        ))
        .await
        .expect("fixture rows");
        let (role, assignment) = grant_delegate_role(&db, delegator).await;

        let mut options = ConnectOptions::new(url);
        options
            .max_connections(1)
            .min_connections(0)
            .sqlx_logging(false);
        let pool = Database::connect(options)
            .await
            .expect("single-connection pool");
        let pid: i32 = pool
            .query_one(Statement::from_string(
                pool.get_database_backend(),
                "SELECT pg_backend_pid() AS pid".to_owned(),
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "pid")
            .unwrap();
        let holder = db.begin().await.expect("holder transaction");
        holder
            .execute_unprepared(&format!(
                "SELECT id FROM mcp_servers WHERE id = '{server}' FOR UPDATE"
            ))
            .await
            .expect("hold the server row");
        let granting = tokio::spawn(async move {
            let (change, rule) = delegated_user_rule(server, delegator, target);
            insert_server_rule(&pool, delegator, server, &change, rule)
                .await
                .map(|_| ())
        });
        let mut waiting = false;
        for _ in 0..250 {
            // PostgreSQL's lock-wait state makes this interleaving independent of task scheduling.
            let row = db.query_one(Statement::from_sql_and_values(db.get_database_backend(), "SELECT COALESCE(wait_event_type = 'Lock', false) AS waiting FROM pg_stat_activity WHERE pid = $1", [pid.into()])).await.unwrap().unwrap();
            if row.try_get::<bool>("", "waiting").unwrap() {
                waiting = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(waiting, "the rule must queue on the server row");
        db.execute_unprepared(&format!(
            "DELETE FROM user_role_assignments WHERE id = '{assignment}'"
        ))
        .await
        .expect("revoke the delegate right");
        holder.commit().await.expect("release the server row");
        let result = tokio::time::timeout(std::time::Duration::from_secs(10), granting)
            .await
            .expect("the rule finishes")
            .expect("rule task");
        let inserted = mcp_access_policies::Entity::find()
            .filter(mcp_access_policies::Column::ServerId.eq(server))
            .all(&db)
            .await
            .unwrap();
        db.execute_unprepared(&format!(
            r#"DELETE FROM mcp_access_policies WHERE "serverId" = '{server}'; DELETE FROM mcp_servers WHERE id = '{server}';
               DELETE FROM role_permissions WHERE "roleId" = '{role}'; DELETE FROM roles WHERE id = '{role}';
               DELETE FROM users WHERE id IN ('{delegator}', '{target}');"#
        ))
        .await
        .expect("cleanup");
        assert!(
            matches!(result, Err(AuthError::PermissionDenied)),
            "{result:?}"
        );
        assert!(inserted.is_empty(), "a refused rule must not be inserted");
    }

    #[tokio::test]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn delegators_cannot_lift_a_server_deny_through_tool_rules_or_delete_it() {
        use sea_orm::{ConnectionTrait, Database};
        let url = std::env::var("GRENGIN_SECURITY_TEST_DATABASE_URL").expect("test database URL");
        assert!(
            url.contains("/grengin_security_test"),
            "refusing a non-test database"
        );
        let db = Database::connect(&url).await.expect("test database");
        let [
            creator,
            delegator,
            denied,
            free,
            server,
            inheriting,
            restricted,
        ] = std::array::from_fn(|_| Uuid::new_v4());
        let (admin_rule, own_rule) = (Uuid::new_v4(), Uuid::new_v4());
        db.execute_unprepared(&format!(
            r#"INSERT INTO users (id, status, email, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt")
                 VALUES ('{creator}', 'active', 'c-{creator}@example.invalid', true, false, now(), now(), now()),
                        ('{delegator}', 'active', 'd-{delegator}@example.invalid', true, false, now(), now(), now()),
                        ('{denied}', 'active', 'x-{denied}@example.invalid', true, false, now(), now(), now()),
                        ('{free}', 'active', 'f-{free}@example.invalid', true, false, now(), now(), now());
               INSERT INTO mcp_servers (id, name, "transportType", "connectionConfig", enabled, "toolCount", "defaultAccess", "createdAt", "updatedAt")
                 VALUES ('{server}', 'Tool override fixture', 'http', '{{}}', true, 2, 'all_users', now(), now());
               INSERT INTO mcp_tools (id, "serverId", "serverName", name, "originalName", "inputSchema", parameters, enabled, "isReadOnly", "inheritAccessFromServer", "createdAt", "updatedAt")
                 VALUES ('{inheriting}', '{server}', 'Tool override fixture', 'inheriting_tool', 'inheriting_tool', '{{}}', '{{}}', true, false, true, now(), now()),
                        ('{restricted}', '{server}', 'Tool override fixture', 'restricted_tool', 'restricted_tool', '{{}}', '{{}}', true, false, false, now(), now());
               INSERT INTO mcp_access_policies (id, "targetType", "serverId", "accessType", permission, "userId", "inheritDepartments", "createdAt", "createdBy")
                 VALUES ('{admin_rule}', 'server', '{server}', 'user', 'denied', '{denied}', true, now(), '{creator}'),
                        ('{own_rule}', 'server', '{server}', 'user', 'read_only', '{free}', true, now(), '{delegator}');"#
        ))
        .await
        .expect("fixture rows");
        let (delegate_role, _) = grant_delegate_role(&db, delegator).await;
        let grant = |user_id| McpAccessRuleInput {
            access_type: McpAccessType::User,
            role_id: None,
            role_name: None,
            department_id: None,
            user_id: Some(user_id),
            permission: McpPermission::Full,
            inherit_departments: None,
        };
        let mut outcomes = Vec::new();
        for (case, tool, inherit_from_server, user) in [
            (
                "turn inheritance off over an admin's server rule",
                inheriting,
                Some(false),
                free,
            ),
            (
                "grant a server-denied user on a restricted tool",
                restricted,
                None,
                denied,
            ),
            ("grant a user nobody else ruled on", restricted, None, free),
        ] {
            let result = replace_tool_access(
                &db,
                delegator,
                Some(server),
                vec![ToolAccessChange {
                    tool_id: tool,
                    inherit_from_server,
                    rules: vec![grant(user)],
                }],
            )
            .await;
            outcomes.push((case, result.is_ok()));
        }
        outcomes.push((
            "delete the admin's server rule",
            delete_server_rule(&db, delegator, server, admin_rule)
                .await
                .is_ok(),
        ));
        outcomes.push((
            "delete the delegator's own server rule",
            delete_server_rule(&db, delegator, server, own_rule)
                .await
                .is_ok(),
        ));
        db.execute_unprepared(&format!(
            r#"DELETE FROM mcp_access_policies WHERE "serverId" = '{server}'; DELETE FROM mcp_tools WHERE "serverId" = '{server}';
               DELETE FROM mcp_servers WHERE id = '{server}'; DELETE FROM user_role_assignments WHERE "roleId" = '{delegate_role}';
               DELETE FROM role_permissions WHERE "roleId" = '{delegate_role}'; DELETE FROM roles WHERE id = '{delegate_role}';
               DELETE FROM users WHERE id IN ('{creator}', '{delegator}', '{denied}', '{free}');"#
        ))
        .await
        .expect("cleanup");
        assert_eq!(
            outcomes,
            [
                ("turn inheritance off over an admin's server rule", false),
                ("grant a server-denied user on a restricted tool", false),
                ("grant a user nobody else ruled on", true),
                ("delete the admin's server rule", false),
                ("delete the delegator's own server rule", true),
            ]
        );
    }

    #[tokio::test]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn a_later_server_deny_revokes_delegated_tool_grants_but_not_admin_exceptions() {
        use crate::services::mcp_tools::resolve_listing_access;
        use sea_orm::{ConnectionTrait, Database};
        let url = std::env::var("GRENGIN_SECURITY_TEST_DATABASE_URL").expect("test database URL");
        assert!(
            url.contains("/grengin_security_test"),
            "refusing a non-test database"
        );
        let db = Database::connect(&url).await.expect("test database");
        let [admin, delegator, target, server, delegated_tool, admin_tool] =
            std::array::from_fn(|_| Uuid::new_v4());
        let super_admin = roles::Entity::find()
            .filter(roles::Column::Name.eq("Super Admin"))
            .one(&db)
            .await
            .unwrap()
            .expect("seeded Super Admin role");
        db.execute_unprepared(&format!(
            r#"INSERT INTO users (id, status, email, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt")
                 VALUES ('{admin}', 'active', 'a-{admin}@example.invalid', true, false, now(), now(), now()),
                        ('{delegator}', 'active', 'd-{delegator}@example.invalid', true, false, now(), now(), now()),
                        ('{target}', 'active', 't-{target}@example.invalid', true, false, now(), now(), now());
               INSERT INTO user_role_assignments (id, "userId", "roleId", "scopeDepartmentId", "assignedBy", "createdAt", "updatedAt")
                 VALUES ('{}', '{admin}', '{}', NULL, '{admin}', now(), now());
               INSERT INTO mcp_servers (id, name, "transportType", "connectionConfig", enabled, "toolCount", "defaultAccess", "createdAt", "updatedAt")
                 VALUES ('{server}', 'Revocation fixture', 'http', '{{}}', true, 2, 'all_users', now(), now());
               INSERT INTO mcp_tools (id, "serverId", "serverName", name, "originalName", "inputSchema", parameters, enabled, "isReadOnly", "inheritAccessFromServer", "createdAt", "updatedAt")
                 VALUES ('{delegated_tool}', '{server}', 'Revocation fixture', 'delegated_tool', 'delegated_tool', '{{}}', '{{}}', true, false, false, now(), now()),
                        ('{admin_tool}', '{server}', 'Revocation fixture', 'admin_tool', 'admin_tool', '{{}}', '{{}}', true, false, false, now(), now());
               INSERT INTO mcp_access_policies (id, "targetType", "serverId", "toolId", "accessType", permission, "userId", "inheritDepartments", "createdAt", "createdBy")
                 VALUES ('{}', 'tool', '{server}', '{delegated_tool}', 'user', 'full', '{target}', true, now(), '{delegator}'),
                        ('{}', 'tool', '{server}', '{admin_tool}', 'user', 'full', '{target}', true, now(), '{admin}');"#,
            Uuid::new_v4(),
            super_admin.id,
            Uuid::new_v4(),
            Uuid::new_v4()
        ))
        .await
        .expect("fixture rows");
        let (delegate_role, _) = grant_delegate_role(&db, delegator).await;
        let server_row = mcp_servers::Entity::find_by_id(server)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let usable = |db: DatabaseConnection, server_row: mcp_servers::Model| async move {
            let tools = mcp_tools::Entity::find()
                .filter(mcp_tools::Column::ServerId.eq(server_row.id))
                .all(&db)
                .await
                .unwrap();
            let mut names: Vec<_> = resolve_listing_access(&db, target, &[server_row], tools)
                .await
                .unwrap()
                .tools
                .into_iter()
                .map(|tool| tool.name)
                .collect();
            names.sort();
            names
        };
        let before = usable(db.clone(), server_row.clone()).await;
        db.execute_unprepared(&format!(
            r#"INSERT INTO mcp_access_policies (id, "targetType", "serverId", "accessType", permission, "userId", "inheritDepartments", "createdAt", "createdBy")
                 VALUES ('{}', 'server', '{server}', 'user', 'denied', '{target}', true, now(), '{admin}');"#,
            Uuid::new_v4()
        ))
        .await
        .expect("later server deny");
        let after = usable(db.clone(), server_row).await;
        db.execute_unprepared(&format!(
            r#"DELETE FROM mcp_access_policies WHERE "serverId" = '{server}'; DELETE FROM mcp_tools WHERE "serverId" = '{server}';
               DELETE FROM mcp_servers WHERE id = '{server}'; DELETE FROM user_role_assignments WHERE "userId" IN ('{admin}', '{delegator}');
               DELETE FROM role_permissions WHERE "roleId" = '{delegate_role}'; DELETE FROM roles WHERE id = '{delegate_role}';
               DELETE FROM users WHERE id IN ('{admin}', '{delegator}', '{target}');"#
        ))
        .await
        .expect("cleanup");
        assert_eq!(before, ["admin_tool", "delegated_tool"]);
        assert_eq!(after, ["admin_tool"]);
    }

    // Runs on the disposable security-test database. With a two-connection pool, three replacements
    // of one tool hold or wait for every connection; the lock holder must finish with its own
    // transaction instead of waiting for a pooled connection that never frees up.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn concurrent_replacements_finish_on_an_exhausted_pool() {
        use sea_orm::{ConnectOptions, ConnectionTrait, Database};
        let url = std::env::var("GRENGIN_SECURITY_TEST_DATABASE_URL").expect("test database URL");
        assert!(
            url.contains("/grengin_security_test"),
            "refusing a non-test database"
        );
        let setup = Database::connect(&url).await.expect("test database");
        let (delegator, server, tool) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        setup
            .execute_unprepared(&format!(
                r#"INSERT INTO users (id, status, email, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt")
                     VALUES ('{delegator}', 'active', 'pool-{delegator}@example.invalid', true, false, now(), now(), now());
                   INSERT INTO mcp_servers (id, name, "transportType", "connectionConfig", enabled, "toolCount", "defaultAccess", "createdAt", "updatedAt")
                     VALUES ('{server}', 'Pool fixture', 'http', '{{}}', true, 1, 'admin_only', now(), now());
                   INSERT INTO mcp_tools (id, "serverId", "serverName", name, "originalName", "inputSchema", parameters, enabled, "isReadOnly", "inheritAccessFromServer", "createdAt", "updatedAt")
                     VALUES ('{tool}', '{server}', 'Pool fixture', 'pool_tool', 'pool_tool', '{{}}', '{{}}', true, false, true, now(), now());"#
            ))
            .await
            .expect("fixture rows");
        let (delegate_role, _) = grant_delegate_role(&setup, delegator).await;

        let mut options = ConnectOptions::new(url.clone());
        options
            .max_connections(2)
            .min_connections(0)
            .acquire_timeout(std::time::Duration::from_secs(3));
        let pool = Database::connect(options)
            .await
            .expect("two-connection pool");
        let change = || ToolAccessChange {
            tool_id: tool,
            inherit_from_server: Some(false),
            rules: vec![McpAccessRuleInput {
                access_type: McpAccessType::User,
                role_id: None,
                role_name: None,
                department_id: None,
                user_id: Some(delegator),
                permission: McpPermission::Denied,
                inherit_departments: None,
            }],
        };
        let tasks: Vec<_> = (0..3)
            .map(|_| {
                let pool = pool.clone();
                let change = change();
                tokio::spawn(async move {
                    replace_tool_access(&pool, delegator, None, vec![change]).await
                })
            })
            .collect();
        let mut outcomes = Vec::new();
        for task in tasks {
            outcomes.push(
                tokio::time::timeout(std::time::Duration::from_secs(20), task)
                    .await
                    .expect("no replacement may hang")
                    .expect("task")
                    .map(|_| ()),
            );
        }
        let kept = mcp_access_policies::Entity::find()
            .filter(mcp_access_policies::Column::ToolId.eq(tool))
            .all(&setup)
            .await
            .expect("tool rules");
        setup
            .execute_unprepared(&format!(
                "DELETE FROM mcp_access_policies WHERE \"toolId\" = '{tool}'; DELETE FROM mcp_tools WHERE id = '{tool}'; \
                 DELETE FROM mcp_servers WHERE id = '{server}'; DELETE FROM user_role_assignments WHERE \"roleId\" = '{delegate_role}'; \
                 DELETE FROM role_permissions WHERE \"roleId\" = '{delegate_role}'; DELETE FROM roles WHERE id = '{delegate_role}'; \
                 DELETE FROM users WHERE id = '{delegator}'"
            ))
            .await
            .expect("cleanup");
        assert!(
            outcomes.iter().all(Result::is_ok),
            "every replacement completes: {outcomes:?}"
        );
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].created_by, Some(delegator));
    }

    // Runs on the disposable security-test database. An admin rule committed while a delegator's
    // replacement waits must be seen by the delegator's check, never deleted by it.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn a_rule_committed_while_a_delegator_waits_is_not_deleted() {
        use sea_orm::{ConnectionTrait, Database, TransactionTrait};
        let url = std::env::var("GRENGIN_SECURITY_TEST_DATABASE_URL").expect("test database URL");
        assert!(
            url.contains("/grengin_security_test"),
            "refusing a non-test database"
        );
        let db = Database::connect(&url).await.expect("test database");
        let (delegator, creator, server, tool) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        db.execute_unprepared(&format!(
            r#"INSERT INTO users (id, status, email, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt")
                 VALUES ('{delegator}', 'active', 'delegator-{delegator}@example.invalid', true, false, now(), now(), now()),
                        ('{creator}', 'active', 'creator-{creator}@example.invalid', true, false, now(), now(), now());
               INSERT INTO mcp_servers (id, name, "transportType", "connectionConfig", enabled, "toolCount", "defaultAccess", "createdAt", "updatedAt")
                 VALUES ('{server}', 'Race fixture', 'http', '{{}}', true, 1, 'admin_only', now(), now());
               INSERT INTO mcp_tools (id, "serverId", "serverName", name, "originalName", "inputSchema", parameters, enabled, "isReadOnly", "inheritAccessFromServer", "createdAt", "updatedAt")
                 VALUES ('{tool}', '{server}', 'Race fixture', 'race_tool', 'race_tool', '{{}}', '{{}}', true, false, true, now(), now());"#
        ))
        .await
        .expect("fixture rows");

        let (delegate_role, _) = grant_delegate_role(&db, delegator).await;
        let holder_db = Database::connect(&url).await.expect("second connection");
        let holder = holder_db.begin().await.expect("holder transaction");
        holder
            .execute_unprepared(&format!(
                "SELECT id FROM mcp_tools WHERE id = '{tool}' FOR UPDATE"
            ))
            .await
            .expect("hold the tool row");
        let replacing = {
            let db = db.clone();
            tokio::spawn(async move {
                replace_tool_access(
                    &db,
                    delegator,
                    None,
                    vec![ToolAccessChange {
                        tool_id: tool,
                        inherit_from_server: Some(false),
                        rules: vec![McpAccessRuleInput {
                            access_type: McpAccessType::User,
                            role_id: None,
                            role_name: None,
                            department_id: None,
                            user_id: Some(delegator),
                            permission: McpPermission::Denied,
                            inherit_departments: None,
                        }],
                    }],
                )
                .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !replacing.is_finished(),
            "the replacement waits for the tool lock"
        );
        holder
            .execute_unprepared(&format!(
                r#"INSERT INTO mcp_access_policies (id, "targetType", "serverId", "toolId", "accessType", permission, "userId", "inheritDepartments", "createdAt", "createdBy")
                     VALUES ('{}', 'tool', '{server}', '{tool}', 'user', 'read_only', '{creator}', true, now(), '{creator}')"#,
                Uuid::new_v4()
            ))
            .await
            .expect("protected rule");
        holder.commit().await.expect("commit the protected rule");

        let outcome = replacing.await.expect("replacement task");
        let kept = mcp_access_policies::Entity::find()
            .filter(mcp_access_policies::Column::ToolId.eq(tool))
            .all(&db)
            .await
            .expect("tool rules");
        db.execute_unprepared(&format!(
            "DELETE FROM mcp_access_policies WHERE \"toolId\" = '{tool}'; DELETE FROM mcp_tools WHERE id = '{tool}'; \
             DELETE FROM mcp_servers WHERE id = '{server}'; DELETE FROM user_role_assignments WHERE \"roleId\" = '{delegate_role}'; \
             DELETE FROM role_permissions WHERE \"roleId\" = '{delegate_role}'; DELETE FROM roles WHERE id = '{delegate_role}'; \
             DELETE FROM users WHERE id IN ('{delegator}', '{creator}')"
        ))
        .await
        .expect("cleanup");
        assert!(
            matches!(outcome, Err(AuthError::PermissionDenied)),
            "{:?}",
            outcome.map(|_| ())
        );
        assert_eq!(kept.len(), 1, "the protected rule must survive");
        assert_eq!(kept[0].created_by, Some(creator));
    }

    fn context() -> McpAccessContext {
        McpAccessContext {
            user_id: Uuid::from_u128(1),
            department_id: Some(Uuid::from_u128(2)),
            department_path: Some("root.child".into()),
            department_depth: Some(1),
            role_ids: HashSet::from([Uuid::from_u128(3)]),
            role_names: HashSet::from(["User".into()]),
            is_admin: false,
        }
    }

    fn rule(access_type: McpAccessType, permission: McpPermission) -> mcp_access_policies::Model {
        mcp_access_policies::Model {
            id: Uuid::new_v4(),
            target_type: McpAccessTarget::Server,
            server_id: Some(Uuid::from_u128(4)),
            tool_id: None,
            access_type,
            permission,
            role_id: Some(Uuid::from_u128(3)),
            role_name: None,
            department_id: Some(Uuid::from_u128(2)),
            user_id: Some(Uuid::from_u128(1)),
            inherit_departments: true,
            inherit_from_server: None,
            created_at: Utc::now(),
            created_by: None,
        }
    }

    fn paths() -> HashMap<Uuid, DepartmentPath> {
        [(2, "root.child", 1), (5, "root", 0), (6, "roots", 0)]
            .into_iter()
            .map(|(id, path, depth)| {
                (
                    Uuid::from_u128(id),
                    DepartmentPath {
                        id: Uuid::from_u128(id),
                        path: path.into(),
                        depth,
                    },
                )
            })
            .collect()
    }

    #[test]
    fn the_newest_rule_wins_between_rules_for_the_same_department() {
        let department = Uuid::new_v4();
        let context = McpAccessContext {
            user_id: Uuid::new_v4(),
            department_id: Some(department),
            department_path: Some("dept".to_string()),
            department_depth: Some(0),
            role_ids: HashSet::new(),
            role_names: HashSet::new(),
            is_admin: false,
        };
        let departments = HashMap::from([(
            department,
            DepartmentPath {
                id: department,
                path: "dept".to_string(),
                depth: 0,
            },
        )]);
        let rule = |permission, minutes_ago| mcp_access_policies::Model {
            id: Uuid::new_v4(),
            target_type: McpAccessTarget::Server,
            server_id: Some(Uuid::nil()),
            tool_id: None,
            access_type: McpAccessType::Department,
            permission,
            role_id: None,
            role_name: None,
            department_id: Some(department),
            user_id: None,
            inherit_departments: true,
            inherit_from_server: None,
            created_at: Utc::now() - Duration::minutes(minutes_ago),
            created_by: None,
        };
        let older_full = rule(McpPermission::Full, 10);
        let newer_denied = rule(McpPermission::Denied, 1);
        for rules in [
            vec![older_full.clone(), newer_denied.clone()],
            vec![newer_denied.clone(), older_full.clone()],
        ] {
            let resolved = resolve_access_from_rules(&context, &rules, &departments).unwrap();
            assert_eq!(resolved.permission, McpPermission::Denied);
        }
    }

    #[test]
    fn delegation_never_grants_more_than_the_delegator_holds() {
        use McpPermission::{Denied, Full, ReadOnly};
        assert!(delegation_within_ceiling(Full, Full));
        assert!(delegation_within_ceiling(Full, ReadOnly));
        assert!(delegation_within_ceiling(ReadOnly, ReadOnly));
        assert!(delegation_within_ceiling(Denied, Denied));
        assert!(delegation_within_ceiling(ReadOnly, Denied));
        assert!(!delegation_within_ceiling(ReadOnly, Full));
        assert!(!delegation_within_ceiling(Denied, ReadOnly));
        assert!(!delegation_within_ceiling(Denied, Full));
    }

    #[test]
    fn batched_rules_preserve_latest_user_override_before_department_and_role() {
        let context = context();
        let old = rule(McpAccessType::User, McpPermission::Denied);
        let mut current = old.clone();
        current.permission = McpPermission::ReadOnly;
        current.created_at += Duration::seconds(1);
        let rules = [
            rule(McpAccessType::Department, McpPermission::Denied),
            old,
            rule(McpAccessType::Role, McpPermission::Denied),
            current,
        ];
        let result = resolve_access_from_rules(&context, &rules, &paths()).unwrap();
        assert_eq!(result.permission, McpPermission::ReadOnly);
        assert!(matches!(result.resolved_via, McpResolvedVia::UserRule));
    }

    #[test]
    fn batched_departments_preserve_specificity_inheritance_and_path_boundaries() {
        let context = context();
        let mut inherited = rule(McpAccessType::Department, McpPermission::ReadOnly);
        inherited.department_id = Some(Uuid::from_u128(5));
        let direct = rule(McpAccessType::Department, McpPermission::Denied);
        let lookup = paths();
        let result = resolve_access_from_rules(&context, &[inherited.clone()], &lookup).unwrap();
        assert_eq!(result.permission, McpPermission::ReadOnly);
        assert!(matches!(
            result.resolved_via,
            McpResolvedVia::DepartmentInherited
        ));
        assert_eq!(
            resolve_access_from_rules(&context, &[inherited.clone(), direct], &lookup)
                .unwrap()
                .permission,
            McpPermission::Denied
        );
        inherited.inherit_departments = false;
        assert!(resolve_access_from_rules(&context, &[inherited.clone()], &lookup).is_none());
        inherited.inherit_departments = true;
        inherited.department_id = Some(Uuid::from_u128(6));
        assert!(resolve_access_from_rules(&context, &[inherited.clone()], &lookup).is_none());
        inherited.department_id = Some(Uuid::new_v4());
        assert!(resolve_access_from_rules(&context, &[inherited], &lookup).is_none());
    }

    #[test]
    fn batched_role_rules_keep_deny_precedence_and_ignore_unmatched_roles() {
        let context = context();
        let read = rule(McpAccessType::Role, McpPermission::ReadOnly);
        let full = rule(McpAccessType::Role, McpPermission::Full);
        let mut denied = rule(McpAccessType::Role, McpPermission::Denied);
        assert_eq!(
            resolve_access_from_rules(
                &context,
                &[read.clone(), full.clone(), denied.clone()],
                &paths()
            )
            .unwrap()
            .permission,
            McpPermission::Denied
        );
        denied.role_id = Some(Uuid::new_v4());
        assert_eq!(
            resolve_access_from_rules(&context, &[read, full, denied], &paths())
                .unwrap()
                .permission,
            McpPermission::Full
        );
    }

    #[test]
    fn no_department_does_not_match_cached_department_paths() {
        let mut context = context();
        context.department_id = None;
        assert!(
            resolve_access_from_rules(
                &context,
                &[rule(McpAccessType::Department, McpPermission::Full)],
                &paths()
            )
            .is_none()
        );
    }

    #[tokio::test]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn a_rejected_server_access_save_keeps_every_existing_rule() {
        use crate::{
            dto::mcp::McpAccessRuleInput,
            models::{mcp_access_policies::McpPermission, mcp_servers::McpDefaultAccess},
        };
        use sea_orm::Database;
        let url = std::env::var("GRENGIN_SECURITY_TEST_DATABASE_URL").expect("test database URL");
        assert!(
            url.contains("/grengin_security_test"),
            "refusing a non-test database"
        );
        let db = Database::connect(&url).await.expect("fixture database");
        let (admin, member, server, department) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let super_admin = roles::Entity::find()
            .filter(roles::Column::Name.eq("Super Admin"))
            .one(&db)
            .await
            .unwrap()
            .expect("seeded Super Admin role");
        let other_role = roles::Entity::find()
            .filter(roles::Column::Name.ne("Super Admin"))
            .one(&db)
            .await
            .unwrap()
            .expect("another seeded role");
        db.execute_unprepared(&format!(
            r#"INSERT INTO users (id, status, email, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt")
                 VALUES ('{admin}', 'active', 'atomic-{admin}@example.invalid', true, false, now(), now(), now()),
                        ('{member}', 'active', 'atomic-{member}@example.invalid', true, false, now(), now(), now());
               INSERT INTO departments (id, name, path, depth, "parentId", "createdAt", "updatedAt")
                 VALUES ('{department}', 'atomic-scope', 'd{}', 0, NULL, now(), now());
               INSERT INTO user_role_assignments (id, "userId", "roleId", "scopeDepartmentId", "assignedBy", "createdAt", "updatedAt")
                 VALUES ('{}', '{admin}', '{}', NULL, '{admin}', now(), now()),
                        ('{}', '{member}', '{}', '{department}', '{admin}', now(), now());
               INSERT INTO mcp_servers (id, name, "transportType", "connectionConfig", enabled, "toolCount", "defaultAccess", "createdAt", "updatedAt")
                 VALUES ('{server}', 'Atomic access fixture', 'http', '{{}}', true, 0, 'all_users', now(), now());
               INSERT INTO mcp_access_policies (id, "targetType", "serverId", "toolId", "accessType", permission, "userId", "inheritDepartments", "createdAt", "createdBy")
                 VALUES ('{}', 'server', '{server}', NULL, 'user', 'denied', '{member}', true, now(), '{admin}');"#,
            department.simple(),
            Uuid::new_v4(), super_admin.id,
            Uuid::new_v4(), other_role.id,
            Uuid::new_v4(),
        ))
        .await
        .expect("fixture rows");

        let context = build_access_context(&db, member)
            .await
            .expect("member context");
        let rule = |user_id| McpAccessRuleInput {
            access_type: McpAccessType::User,
            role_id: None,
            role_name: None,
            department_id: None,
            user_id: Some(user_id),
            permission: McpPermission::Full,
            inherit_departments: None,
        };
        let rejected = replace_server_access(
            &db,
            admin,
            server,
            McpServerAccessUpdate {
                default_access: Some(McpDefaultAccess::AdminOnly),
                rules: Some(vec![rule(member), rule(Uuid::new_v4())]),
            },
        )
        .await;
        let rules = mcp_access_policies::Entity::find()
            .filter(mcp_access_policies::Column::ServerId.eq(server))
            .all(&db)
            .await
            .unwrap();
        let default_access = mcp_servers::Entity::find_by_id(server)
            .one(&db)
            .await
            .unwrap()
            .unwrap()
            .default_access;
        let accepted = replace_server_access(
            &db,
            admin,
            server,
            McpServerAccessUpdate {
                default_access: None,
                rules: Some(vec![rule(member)]),
            },
        )
        .await;
        let replaced = mcp_access_policies::Entity::find()
            .filter(mcp_access_policies::Column::ServerId.eq(server))
            .all(&db)
            .await
            .unwrap();
        db.execute_unprepared(&format!(
            r#"DELETE FROM mcp_access_policies WHERE "serverId" = '{server}';
               DELETE FROM mcp_servers WHERE id = '{server}';
               DELETE FROM user_role_assignments WHERE "userId" IN ('{admin}', '{member}');
               DELETE FROM departments WHERE id = '{department}';"#
        ))
        .await
        .expect("fixture cleanup");

        assert!(
            context.role_ids.is_empty() && context.role_names.is_empty(),
            "a department-scoped role must not satisfy org-wide MCP role rules"
        );
        assert!(rejected.is_err());
        assert_eq!(
            rules.len(),
            1,
            "a rejected save must keep the existing deny rule"
        );
        assert_eq!(rules[0].permission, McpPermission::Denied);
        assert_eq!(default_access, McpDefaultAccess::AllUsers);
        assert!(accepted.is_ok());
        assert_eq!(replaced.len(), 1);
        assert_eq!(replaced[0].permission, McpPermission::Full);
    }
}
