# Microsoft SSO app changes

Changing the Microsoft client ID changes the app-specific subject. Grengin can keep the local user and roles when both sign-ins provide the same verified Microsoft tenant and object IDs. Existing subject-only identities keep working in their original app. This change does not add an automatic app switch or replace existing sign-in policies.

1. Deploy the updated SSO broker before switching applications. The broker sends the additional IDs only for a verified Microsoft ID token. Older APIs ignore the extra claims; a broker that omits them still supports the original subject-based sign-in.
2. Deploy the API while the old configuration still works. Users collect their IDs on their next successful sign-in; there is no database migration or email-based backfill.
3. Before changing the Microsoft configuration, verify a separate working administrator sign-in. The last-admin guard does not count stored Microsoft IDs as proof the new app works. A guest whose new sign-in lands in another tenant, or a user who never collected IDs, may still need a recovery path.

Before rollout, test a disposable instance with a real Microsoft login: confirm the updated broker and direct app supply the same verified pair in the same tenant; confirm the local user ID and roles survive the change; confirm removing the only administrator sign-in is refused; then use the separate administrator login to restore the previous configuration and sign in again. Do not remove the old access path for unmatched users based on a successful admin login alone.
