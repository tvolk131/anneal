-- Rows a v2.9.0 installation holds before the upgrade (consumer-authored).
INSERT INTO "user" (user_id, username, password, role, created_at) VALUES
  ('a0000000-0000-4000-8000-000000000001', 'owner', '$2b$10$seedhash', 'admin', '2024-01-02 03:04:05+00'),
  ('a0000000-0000-4000-8000-000000000002', 'analyst', '$2b$10$seedhash', 'user', '2024-01-03 03:04:05+00');
INSERT INTO website (website_id, name, domain, share_id, user_id, created_at) VALUES
  ('b0000000-0000-4000-8000-000000000001', 'Docs', 'docs.example.com', 'docs-share', 'a0000000-0000-4000-8000-000000000001', '2024-01-05 00:00:00+00'),
  ('b0000000-0000-4000-8000-000000000002', 'Shop', 'shop.example.com', NULL, 'a0000000-0000-4000-8000-000000000002', '2024-01-06 00:00:00+00');
INSERT INTO session (session_id, website_id, hostname, browser, os, device, screen, language, country, subdivision1, city, created_at) VALUES
  ('c0000000-0000-4000-8000-000000000001', 'b0000000-0000-4000-8000-000000000001', 'docs.example.com', 'firefox', 'Linux', 'desktop', '1920x1080', 'en-US', 'DE', 'DE-BE', 'Berlin', '2024-02-01 10:00:00+00'),
  ('c0000000-0000-4000-8000-000000000002', 'b0000000-0000-4000-8000-000000000001', 'docs.example.com', 'safari', 'iOS', 'mobile', '390x844', 'fr-FR', 'FR', 'FR-75', 'Paris', '2024-02-01 11:00:00+00'),
  ('c0000000-0000-4000-8000-000000000003', 'b0000000-0000-4000-8000-000000000002', 'shop.example.com', 'chrome', 'Windows', 'desktop', '2560x1440', 'en-GB', 'GB', 'GB-ENG', 'London', '2024-02-02 09:00:00+00');
INSERT INTO website_event (event_id, website_id, session_id, created_at, url_path, url_query, referrer_domain, page_title, event_type, event_name) VALUES
  ('d0000000-0000-4000-8000-000000000001', 'b0000000-0000-4000-8000-000000000001', 'c0000000-0000-4000-8000-000000000001', '2024-02-01 10:00:01+00', '/', NULL, 'google.com', 'Home', 1, NULL),
  ('d0000000-0000-4000-8000-000000000002', 'b0000000-0000-4000-8000-000000000001', 'c0000000-0000-4000-8000-000000000001', '2024-02-01 10:05:00+00', '/install', 'v=2', NULL, 'Install', 1, NULL),
  ('d0000000-0000-4000-8000-000000000003', 'b0000000-0000-4000-8000-000000000001', 'c0000000-0000-4000-8000-000000000001', '2024-02-01 10:06:00+00', '/install', NULL, NULL, 'Install', 2, 'copy-command'),
  ('d0000000-0000-4000-8000-000000000004', 'b0000000-0000-4000-8000-000000000001', 'c0000000-0000-4000-8000-000000000002', '2024-02-01 11:00:30+00', '/', NULL, 'news.ycombinator.com', 'Home', 1, NULL),
  ('d0000000-0000-4000-8000-000000000005', 'b0000000-0000-4000-8000-000000000002', 'c0000000-0000-4000-8000-000000000003', '2024-02-02 09:00:10+00', '/cart', NULL, NULL, 'Cart', 1, NULL),
  ('d0000000-0000-4000-8000-000000000006', 'b0000000-0000-4000-8000-000000000002', 'c0000000-0000-4000-8000-000000000003', '2024-02-02 09:01:00+00', '/checkout', NULL, NULL, 'Checkout', 2, 'purchase');
INSERT INTO event_data (event_data_id, website_id, website_event_id, event_key, string_value, number_value, date_value, data_type, created_at) VALUES
  ('e0000000-0000-4000-8000-000000000001', 'b0000000-0000-4000-8000-000000000001', 'd0000000-0000-4000-8000-000000000003', 'shell', 'bash', NULL, NULL, 1, '2024-02-01 10:06:00+00'),
  ('e0000000-0000-4000-8000-000000000002', 'b0000000-0000-4000-8000-000000000002', 'd0000000-0000-4000-8000-000000000006', 'revenue', '49.9000', 49.9, NULL, 2, '2024-02-02 09:01:00+00'),
  ('e0000000-0000-4000-8000-000000000003', 'b0000000-0000-4000-8000-000000000002', 'd0000000-0000-4000-8000-000000000006', 'currency', 'EUR', NULL, NULL, 1, '2024-02-02 09:01:00+00');
INSERT INTO session_data (session_data_id, website_id, session_id, session_key, string_value, data_type, created_at, deleted_at) VALUES
  ('f0000000-0000-4000-8000-000000000001', 'b0000000-0000-4000-8000-000000000002', 'c0000000-0000-4000-8000-000000000003', 'plan', 'pro', 1, '2024-02-02 09:00:10+00', NULL);
INSERT INTO team (team_id, name, access_code, created_at) VALUES
  ('90000000-0000-4000-8000-000000000001', 'Growth', 'team_growth01', '2024-01-10 00:00:00+00');
INSERT INTO team_user (team_user_id, team_id, user_id, role, created_at) VALUES
  ('91000000-0000-4000-8000-000000000001', '90000000-0000-4000-8000-000000000001', 'a0000000-0000-4000-8000-000000000002', 'team-member', '2024-01-10 00:00:00+00');
INSERT INTO team_website (team_website_id, team_id, website_id, created_at) VALUES
  ('92000000-0000-4000-8000-000000000001', '90000000-0000-4000-8000-000000000001', 'b0000000-0000-4000-8000-000000000002', '2024-01-11 00:00:00+00');
