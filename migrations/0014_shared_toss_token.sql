SELECT pg_advisory_xact_lock(hashtextextended('toss:shared-oauth-schema', 0));
CREATE SCHEMA IF NOT EXISTS toss_auth;
CREATE TABLE IF NOT EXISTS toss_auth.oauth_tokens (
    client_key text PRIMARY KEY,
    bearer text NOT NULL,
    expires_at timestamptz NOT NULL
);
REVOKE ALL ON toss_auth.oauth_tokens FROM PUBLIC;
