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
  the user removed access in their Google account. For a broker sign-in the broker
  learns this at its next refresh, so it shows within one access-token lifetime
  (about an hour for Google);
- a direct sign-in that cannot renew itself had its access token rejected (HTTP 401)
  by the provider or remote MCP server;
- a sign-in or API key expired and there is no way to renew it.

A network error, a timeout or a provider outage never sets it; the connector stays
`connected` and the chat step fails like any other error ("Connector unavailable,
try again", "Timed out"). A sign-in that renews itself stays `connected`, including
after a 401: the next use renews it. A 401 on a broker sign-in never marks it on its
own, because the broker can still refresh; only the broker reporting
`connector_reconnect_required` does. A 401 from a redirect target (for example an
expired pre-signed download URL) never counts: those requests carry no credentials.

The state is learned when the connector is next used or renewed; nothing polls
providers in the background. A failure only ever changes the sign-in that issued the
refused token: if the user reconnected in the meantime, the new sign-in is kept.

To reconnect a sign-in connector, call `POST /mcp/connections/{server_id}/authorize`
(the webapp's `startMcpAuthorization(serverId, { connectorKey })`) and open the
returned authorization URL. For a connection that stopped working the backend
replaces it with a new one with explicit consent, keeping the on/off choice; no
disconnect call is needed. Until the new sign-in completes, including when the user
abandons it or the old grant's revocation is still finishing (409), the connector
keeps showing `needs_reconnect`. Once the sign-in completes it shows as `connected`.
API-key connectors reconnect by sending a new key to
`POST /mcp/connections/{server_id}/credentials`.

A disconnect clears the connection's first-signed-in time (`connectedAt`); a
replacement keeps it. That is how a disconnect still finishing is told apart from a
reconnect in progress.

## Signal in chat

When the model tries to use a connector that needs reconnecting, the chat stream
sends this event once per connector per reply, and the tool round ends:

```text
event: mcp_reconnect_required
data: {"text":"Reconnect Gmail to continue.","server_id":"...","server_name":"Gmail","tool_name":"search_threads","tool_call_id":"call_1"}
```

The tool result that follows has `status: "error"`, state `needs_input` and
`summary.text` `Sign-in required`. A connector the user isn't connected to keeps the
existing `mcp_oauth_required` event, which carries an `authorization_url`.
API-key connectors don't send `mcp_reconnect_required`.
