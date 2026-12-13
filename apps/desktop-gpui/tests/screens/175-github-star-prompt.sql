-- The fictional library already answered Home's GitHub star card, so Home shows its timeline
-- as the shipping app does.
INSERT INTO
  app_settings (id, value_json)
VALUES
  ('github_star_prompt_answered', 'true');
