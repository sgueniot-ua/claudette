-- Structured API error the Claude CLI attached to an assistant stream event
-- (`authentication_failed`, `oauth_org_not_allowed`, `rate_limit`, ...).
--
-- Drives the in-chat sign-in callout for assistant messages instead of
-- substring-matching the reply text. Nullable: NULL for normal replies and
-- every historical row.
ALTER TABLE chat_messages ADD COLUMN api_error TEXT;
