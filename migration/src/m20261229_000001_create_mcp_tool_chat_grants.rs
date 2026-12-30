// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(McpToolChatGrants::Table)
                    .if_not_exists()
                    .col(
                        ColumnDef::new(McpToolChatGrants::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(McpToolChatGrants::ConversationId)
                            .uuid()
                            .not_null(),
                    )
                    .col(ColumnDef::new(McpToolChatGrants::UserId).uuid().not_null())
                    .col(
                        ColumnDef::new(McpToolChatGrants::ServerId)
                            .uuid()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(McpToolChatGrants::ToolName)
                            .text()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(McpToolChatGrants::CreatedAt)
                            .timestamp_with_time_zone()
                            .not_null()
                            .default(Expr::current_timestamp()),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk-mcp-tool-chat-grants-conversation-id")
                            .from(McpToolChatGrants::Table, McpToolChatGrants::ConversationId)
                            .to(Conversations::Table, Conversations::Id)
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk-mcp-tool-chat-grants-user-id")
                            .from(McpToolChatGrants::Table, McpToolChatGrants::UserId)
                            .to(Users::Table, Users::Id)
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk-mcp-tool-chat-grants-server-id")
                            .from(McpToolChatGrants::Table, McpToolChatGrants::ServerId)
                            .to(McpServers::Table, McpServers::Id)
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await?;

        // One grant per (chat, user, server, tool), so "always allow in this chat" is idempotent.
        manager
            .create_index(
                Index::create()
                    .if_not_exists()
                    .name("uq-mcp-tool-chat-grants-scope")
                    .table(McpToolChatGrants::Table)
                    .col(McpToolChatGrants::ConversationId)
                    .col(McpToolChatGrants::UserId)
                    .col(McpToolChatGrants::ServerId)
                    .col(McpToolChatGrants::ToolName)
                    .unique()
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(McpToolChatGrants::Table)
                    .if_exists()
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum McpToolChatGrants {
    #[sea_orm(iden = "mcp_tool_chat_grants")]
    Table,
    #[sea_orm(iden = "id")]
    Id,
    #[sea_orm(iden = "conversationId")]
    ConversationId,
    #[sea_orm(iden = "userId")]
    UserId,
    #[sea_orm(iden = "serverId")]
    ServerId,
    #[sea_orm(iden = "toolName")]
    ToolName,
    #[sea_orm(iden = "createdAt")]
    CreatedAt,
}

#[derive(DeriveIden)]
enum Conversations {
    #[sea_orm(iden = "conversations")]
    Table,
    #[sea_orm(iden = "id")]
    Id,
}

#[derive(DeriveIden)]
enum Users {
    #[sea_orm(iden = "users")]
    Table,
    #[sea_orm(iden = "id")]
    Id,
}

#[derive(DeriveIden)]
enum McpServers {
    #[sea_orm(iden = "mcp_servers")]
    Table,
    #[sea_orm(iden = "id")]
    Id,
}
