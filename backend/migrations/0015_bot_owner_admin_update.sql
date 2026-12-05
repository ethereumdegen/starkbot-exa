-- Bot admins, and the bot's owner (its creator) while still a member, rename and recolor the
-- bot. bot_directory covered every command: any member passed its USING and only the creator
-- its WITH CHECK, so updates ignored current membership and deletes were member-wide. Split
-- it per command.
DROP POLICY bot_directory ON bots;
CREATE POLICY bot_directory ON bots FOR SELECT
USING(starkbot_bot_caller_role(bots.id) IS NOT NULL);
CREATE POLICY bot_create ON bots FOR INSERT
WITH CHECK(created_by=nullif(current_setting('app.user_id',true),'')::uuid);
CREATE POLICY bot_owner_admin_update ON bots FOR UPDATE
USING(starkbot_bot_caller_role(bots.id)='admin'
  OR (created_by=nullif(current_setting('app.user_id',true),'')::uuid AND starkbot_bot_caller_role(bots.id) IS NOT NULL))
WITH CHECK(starkbot_bot_caller_role(bots.id)='admin'
  OR (created_by=nullif(current_setting('app.user_id',true),'')::uuid AND starkbot_bot_caller_role(bots.id) IS NOT NULL));
