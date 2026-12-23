# Authentication page (Control Hub): API

These endpoints back the redesigned `/admin/settings` Authentication page. Everything
under `/admin/sso-providers` keeps working as before. The new fields are additions,
and a request that doesn't use them behaves as it did.

## Provider status and setup

Every provider in `GET /admin/sso-providers`, `GET /admin/sso-providers/{id}` and the
create/update responses now carries these fields:

| Field | Type | Meaning |
|---|---|---|
| `status` | `draft` \| `configured` \| `active` | `active` when enabled. Otherwise `configured` if setup is complete, or `draft` if something is missing. |
| `missing_fields` | string[] (omitted when empty) | What setup still needs, from `name`, `client_id`, `client_secret`, `issuer_url`, `redirect_url`. |
| `health` | object | See [Health](#health). |
| `use_pkce` | bool | PKCE (S256) on the code exchange. |
| `link_by_verified_email` | bool | A first sign-in links to an existing account with the same verified email. |
| `client_secret_expires_at` | timestamp (omitted when unset) | When the admin says the client secret expires. |

Status is computed from the saved settings; there's no separate flag to keep in sync.
Filling in the last missing field moves a draft to `configured` without further action.
Providers on the Grengin SSO proxy never count as missing anything.

## Saving a draft

Send `save_as_draft: true` to save an incomplete setup. It works on both
`POST /admin/sso-providers` and `PUT /admin/sso-providers/{id}`.

- Only the fields you send are saved. Nothing is validated with the identity provider,
  and no `validation_token` is needed.
- URLs that you send must still be well formed.
- The provider stays disabled.
- On PUT, a draft save is refused with `6307` (`field` names the cause) when:
  - the provider is enabled (`save_as_draft`);
  - the request has `is_enabled: true` (`is_enabled`);
  - the provider is on the proxy, or the request sets `use_grengin_proxy` (`use_grengin_proxy`);
  - the request changes the slug (`provider`).
- When a draft changes the issuer, tenant or provider type without a new secret, the
  stored secret is cleared. A secret is never sent to a destination it wasn't entered
  for. The provider then lists `client_secret` in `missing_fields`.

A POST without `save_as_draft` needs a complete setup. If anything is missing it returns
`409` with code `6405` (see [Errors](#errors)). The provider is created disabled, as before.

### Defaults on create

- `name` defaults to the catalog name, for example "Keycloak".
- If `redirect_url` is absent, it is derived:
  - with `frontend_hosted_url`, it is `{origin of frontend_hosted_url}/auth/{provider}/callback`;
  - without it, the workspace address is used.
- `issuer_url` accepts the issuer itself (a Keycloak realm URL such as
  `https://id.example.com/realms/acme`) or its discovery URL
  (`…/.well-known/openid-configuration`). The discovery suffix is removed.
- `issuer_url` defaults for `google`, for `azure` when `tenant_id` is given, and for `apple`.

## Enabling

Enable with `PUT {is_enabled: true}` and a `validation_token`, as today. A provider
whose setup is incomplete is refused before validation, with `6405` listing the missing
fields.

## PKCE and email linking

`use_pkce` and `link_by_verified_email` can be sent to:

- POST and PUT `/admin/sso-providers`;
- `POST /admin/sso-providers/{id}/validate`.

They set `configuration.pkce` and `configuration.emailLinking`, so they're part of what
the validation token covers. Send the same values to `validate` and to the PUT that
uses its token.

- `use_pkce` defaults to `true`. It can't be turned off, except for Apple, whose token
  endpoint refuses PKCE (Apple must be `false`). A wrong value returns `6307` with
  `field: use_pkce`.
- `link_by_verified_email` defaults to `true`.

## Client secret expiry

`client_secret_expires_at` can be sent on POST and PUT. On PUT, `null` clears it and
leaving the field out keeps it. A new `client_secret` sent without an expiry clears the
stored date, because that date belonged to the old secret. Proxy providers have no
secret of their own and refuse a date.

## Health

```json
"health": {
  "status": "active | needs_attention | error",
  "reason": "client_secret_expired",
  "message": "The client secret expired on 3 Dec 2026; people can't sign in.",
  "last_sign_in_at": "2026-12-17T09:12:00Z",
  "last_failure_at": "2026-12-16T18:40:00Z"
}
```

`reason` and `message` are omitted when the status is `active`. `message` is English
text for display. Branch on `reason`. Only the most important problem is reported, in
this order:

| `reason` | `status` | When |
|---|---|---|
| `provider_unavailable` | error | The provider is enabled, but Grengin couldn't start its sign-in (for example, discovery failed). |
| `client_secret_expired` | error | `client_secret_expires_at` has passed. |
| `client_secret_expired` | error | The provider said the secret expired at the last sign-in (Microsoft `AADSTS7000222`). |
| `client_credentials_rejected` | error | The token endpoint rejected the client ID or secret at the last sign-in. |
| `client_not_authorized` | error | The provider doesn't allow this client to sign people in. |
| `redirect_uri_mismatch` | error | The provider's app registration doesn't list the redirect URL. |
| `token_verification_failed` | needs_attention | The provider's ID token didn't verify even with freshly fetched keys. |
| `provider_unreachable` | needs_attention | The last sign-in couldn't reach the provider. |
| `provider_error` | needs_attention | The provider returned an unexpected error at the last sign-in. |
| `setup_incomplete` | needs_attention | The provider is a draft. |
| `client_secret_expiring` | needs_attention | `client_secret_expires_at` is within 30 days. |

How failures are recorded:

- A failure counts only until the next successful sign-in.
- Saving new credentials (a client ID, a secret, or a proxy switch) clears the last
  failure.
- Failures come only from Grengin's own server-to-server calls to the provider. Anyone
  can open a sign-in and send the callback a fake error, so errors on the browser
  callback and a person's own problems (a cancelled sign-in, a domain that isn't allowed,
  an expired code) never change health.

## Catalog: `GET /admin/sso-providers/catalog`

Requires `sso_providers:view`.

```json
{
  "deployment_type": "cloud | self_hosted",
  "grengin_proxy_available": true,
  "providers": [
    {
      "provider": "keycloak",
      "name": "Keycloak",
      "group": "direct",
      "description": "A Keycloak realm: paste the realm URL or its OpenID discovery URL.",
      "coming_soon": false,
      "required_fields": ["issuer_url", "client_id", "client_secret"],
      "redirect_url": "https://chat.example.com/auth/keycloak/callback",
      "provider_id": "…"
    }
  ]
}
```

- `deployment_type` is `cloud` on grengin.com workspaces and `self_hosted` elsewhere.
- `grengin_proxy_available` is true on cloud. It is also true on a self-hosted instance
  that already uses the proxy.
- The entries are:

  | Group | Providers |
  |---|---|
  | `via_grengin` | Google, Microsoft (`azure`) |
  | `direct` | Google, Microsoft, Keycloak, OpenID Connect (`oidc`) |
  | `direct`, `coming_soon` | SAML |

- `issuer_url` is a suggested default when there is one.
- `provider_id` is the saved provider with that slug. Setting up that entry is a PUT to
  it, not a POST.

Google and Microsoft each have one provider row, so only one of their two methods can
be active at a time. `use_grengin_proxy` on that row picks which one.

## Redirect URL before creating: `GET /admin/sso-providers/callback-url`

Requires `sso_providers:view`.

- Request: `?provider=keycloak&frontend_hosted_url=https://chat.example.com`.
- Response: `{"provider": "keycloak", "redirect_url": "https://chat.example.com/auth/keycloak/callback"}`.
- Without `frontend_hosted_url`, the workspace address is used.

## Lockout protection

Disabling or deleting a provider is refused with `409` code `6403` in two cases:

- no administrator could sign in afterwards (unchanged);
- no working sign-in method would remain at all (new). This applies even if no
  administrator has signed in with that method yet, because SSO is the only way in.

## Errors

| Code | HTTP | Meaning |
|---|---|---|
| `6405` | 409 | Setup incomplete. `params.fields` is a comma-separated list of the missing fields. Keys: `error.auth.sso.setup_incomplete.{description,solution}`. |
| `6403` | 409 | The change would lock administrators, or everyone, out. |
| `6307` | 400 | A field conflicts with the request (`params.field`). |
| `6200` | 400 | Invalid provider slug or provider configuration. |

## Not included

- **SAML.** It is listed as `coming_soon` only.
- **Health history.** Only the latest success and failure are kept.
