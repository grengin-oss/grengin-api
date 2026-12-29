# Connector tool prompts

Deploy the API and the prompt-aware webapp together. Run the migration through
`m20261229_000001_create_mcp_tool_chat_grants` before using chat-wide approvals.

- `mcp_approval_required` and `mcp_elicitation_required` each include a fresh
  `prompt_id` UUID. Use it as the UI key, not `tool_id`: one call can ask multiple
  questions. Keep the `tool_id` for tool status and results.
- POST to `/chat/stream/{message_id}/tool-decision` or
  `/chat/stream/{message_id}/elicitation` with both IDs and the decision. A form
  answer can also include `content`. The owner receives 202 when the answer
  was delivered, or 409 when the prompt has already closed. Retrying an answer
  cannot answer another prompt.
- A prompt can wait up to 90 seconds. Questions from the connector do not
  extend the connector's existing tool deadline. Stop ends the wait. A browser
  disconnect does not extend either deadline.
- Only tools explicitly marked read-only skip approval. Do not infer that a
  tool is read-only from its name. An explicit denial produces a declined tool
  result and does not count as a successful connector execution.
- URL prompts show the full HTTPS destination before opening it. Opening the
  link records consent to visit that page, not completion of an external flow.

Interactive MCP calls get their own transport so a late message has nowhere
to go except the session that received it. Listing and non-interactive calls
continue to use cached sessions. Connectors that depend on retaining transport
state across separate calls should be checked on staging before rollout.
