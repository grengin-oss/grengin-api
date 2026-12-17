# Chat Tools popup: working and needs-reconnect connectors

Status: backend implemented. Frontend still to build against this contract.

The chat Tools popup lists the user's working connectors, plus those that stopped
working without the user disconnecting them, so the user knows when to reconnect.

## Load the popup list

`GET /mcp-servers?chat_tools=true` returns only connectors whose
`connection_state` is `connected` or `needs_reconnect`. It never returns:

- connectors the user disconnected, even while the disconnect is still finishing;
- connectors the user never connected, or whose first sign-in never finished;
- connectors an admin disabled, removed or denied to the user.

Each entry is the existing catalog entry; the popup needs these fields:

| Field | Meaning |
| --- | --- |
| `id` | Server id; send it in `selected_mcp_servers` when switched on |
| `name`, `icon` | Display name and logo |
| `connection_state` | `connected` (working) or `needs_reconnect` |
| `enabled_in_chat` | The user's on/off choice for chats; `true` unless switched off |

Connectors that need no per-user sign-in (set up by an admin for everyone) are
listed as `connected` while the admin's connection works.

## Switch a connector on or off

`PUT /mcp-servers/{server_id}/chat-preference` with `{"enabled_in_chat": false}`
returns `{"server_id": "...", "enabled_in_chat": false}`. Unknown fields are
rejected with 422. Any connector the list can show can be switched, including one
the user reaches only through a tool-level grant; others return 404.

The choice is stored per user, so it is the same on every device and in every new
chat. Connectors start switched on. Disconnecting forgets the choice, so a new
connection starts switched on again. The backend does not filter chats by this
choice: the frontend sends the switched-on ids in `selected_mcp_servers`.

## When a connector needs reconnecting

`needs_reconnect` is stored only when the user must sign in again:

- the provider refused to renew the sign-in (`invalid_grant`), for example because
  the user removed access in their Google account;
- the provider or remote MCP server rejected the access token (HTTP 401) on a
  connector call and the sign-in cannot renew itself;
- the access token expired and there is no way to renew it.

A network error, a timeout or a provider outage never sets it; the connector stays
`connected` and the chat result reads "Connector unavailable, try again". A sign-in
that renews itself stays `connected`, including after a 401 when a renewal is
possible: the next use renews it.

The state is learned when the connector is next used or renewed; nothing polls
providers in the background. A failure only ever changes the sign-in that issued the
refused token: if the user reconnected in the meantime, the new sign-in is kept.

To reconnect, call `POST /mcp/connections/{server_id}/authorize` and open the
returned `authorization_url` (the existing `startMcpAuthorization(serverId)` does
this). For a connection that stopped working the backend revokes it and starts a
new one with explicit consent, keeping the on/off choice; no disconnect call is
needed. Once the sign-in completes the connector shows as `connected`.

## Signal in chat

When the model tries to use a connector that needs reconnecting, the chat stream
sends this event once per connector per reply, and the tool round ends:

```text
event: mcp_reconnect_required
data: {"text":"Reconnect Gmail to continue.","server_id":"...","server_name":"Gmail","tool_name":"search_threads","tool_call_id":"call_1"}
```

The tool result that follows has `status: "error"` and the summary
`Sign-in required`. A connector the user never connected keeps the existing
`mcp_oauth_required` event, which carries an `authorization_url`.
