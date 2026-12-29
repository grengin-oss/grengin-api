# Connector tool prompts

Run the migration through `m20261229_000001_create_mcp_tool_chat_grants` before
starting this version.

A client that can show and answer these prompts sends `"tool_prompts": true` with
every chat request (send, edit and regenerate). Without it the API doesn't ask:
connector tools run without approval, as they did before 1.0.5, and connectors are
told that questions aren't supported. Older webapps therefore keep working, and
users get approvals once their webapp is updated.

Approval is therefore opt-in for the client, not a guarantee enforced by the server:
anyone who can call the chat API directly can leave the flag out and run write tools
without being asked. Don't rely on it as an access control. To keep a user from
running a tool, remove their access to the connector.

- `mcp_approval_required` and `mcp_elicitation_required` each include a fresh
  `prompt_id` UUID. Use it as the UI key, not `tool_id`: one call can ask multiple
  questions. Keep the `tool_id` for tool status and results.
- POST to `/chat/stream/{message_id}/tool-decision` or
  `/chat/stream/{message_id}/elicitation` with both IDs and the decision. A form
  answer can also include `content`. The owner receives 202 when the answer
  was delivered, or 409 when the prompt has already closed. Both requests are
  limited to 64 KiB; a form answer that fails the requested schema returns 422
  without consuming the prompt. Retrying an answer cannot answer another prompt.
- `mcp_prompt_resolved` contains only `prompt_id` and `decision`, never the
  answer contents. Reconnect clients can replay it to close the same card.
  A tool that resumes after an answer sends `tool_status: running`.
- A prompt can wait up to 90 seconds. Questions from the connector do not
  extend the connector's existing tool deadline. Stop ends the wait. A browser
  disconnect does not extend either deadline.
- Only tools explicitly marked read-only skip approval. Do not infer that a
  tool is read-only from its name. An explicit denial produces a declined tool
  result and does not count as a successful connector execution.
- The connector and its current access must be ready before asking for approval.
  “Always allow in this chat” takes effect only after the approved tool call succeeds.
- URL prompts show the full HTTPS destination before opening it. Opening the
  link records consent to visit that page, not completion of an external flow.

Each chat has its own connection to an HTTP connector, reused by that chat's calls
and closed after the connector's usual idle time. Users and chats never share one, so
a question can only reach the chat that caused it. A call that times out or is
stopped closes the connection, and the next call opens a new one.

Within a chat, a question is shown only when it arrives on the running call's own
response stream, and progress only when it carries that call's progress token.
Anything late from an earlier call is declined or dropped. Some connectors ask on
their separate event stream, which doesn't say which call a question is for. Such a
question is shown only during the first call on a connection. Once a connector has
asked that way, every later call to it gets a new connection. If the first such
question comes on a reused connection, it is declined and asking works from the next
call on.

Command-line
(stdio) connectors are one process shared by all users: their write tools still ask
for approval, but they can't ask questions or report progress.
