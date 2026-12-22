-- Rows a v2.13.0 installation holds before the upgrade (consumer-authored).
INSERT INTO "user" (user_id, username, password, role, display_name, created_at) VALUES
  ('a0000000-0000-4000-8000-000000000001', 'owner', '$2b$10$seedhash', 'admin', 'Owner', '2024-01-02 03:04:05+00');
INSERT INTO team (team_id, name, access_code, created_at) VALUES
  ('90000000-0000-4000-8000-000000000001', 'Growth', 'team_growth01', '2024-01-10 00:00:00+00');
INSERT INTO website (website_id, name, domain, user_id, created_by, team_id, created_at) VALUES
  ('b0000000-0000-4000-8000-000000000001', 'Docs', 'docs.example.com', 'a0000000-0000-4000-8000-000000000001', 'a0000000-0000-4000-8000-000000000001', NULL, '2024-01-05 00:00:00+00'),
  ('b0000000-0000-4000-8000-000000000002', 'Shop', 'shop.example.com', NULL, 'a0000000-0000-4000-8000-000000000001', '90000000-0000-4000-8000-000000000001', '2024-01-06 00:00:00+00');
INSERT INTO session (session_id, website_id, browser, os, device, country, created_at) VALUES
  ('c0000000-0000-4000-8000-000000000001', 'b0000000-0000-4000-8000-000000000001', 'firefox', 'Linux', 'desktop', 'DE', '2024-06-01 10:00:00+00'),
  ('c0000000-0000-4000-8000-000000000003', 'b0000000-0000-4000-8000-000000000002', 'chrome', 'Windows', 'desktop', 'GB', '2024-06-02 09:00:00+00');
INSERT INTO website_event (event_id, website_id, session_id, visit_id, created_at, url_path, page_title, event_type, event_name) VALUES
  ('d0000000-0000-4000-8000-000000000001', 'b0000000-0000-4000-8000-000000000001', 'c0000000-0000-4000-8000-000000000001', '70000000-0000-4000-8000-000000000001', '2024-06-01 10:00:01+00', '/', 'Home', 1, NULL),
  ('d0000000-0000-4000-8000-000000000002', 'b0000000-0000-4000-8000-000000000001', 'c0000000-0000-4000-8000-000000000001', '70000000-0000-4000-8000-000000000001', '2024-06-01 10:05:00+00', '/install', 'Install', 1, NULL),
  ('d0000000-0000-4000-8000-000000000006', 'b0000000-0000-4000-8000-000000000002', 'c0000000-0000-4000-8000-000000000003', '70000000-0000-4000-8000-000000000003', '2024-06-02 09:01:00+00', '/checkout', 'Checkout', 2, 'purchase');
INSERT INTO event_data (event_data_id, website_id, website_event_id, data_key, string_value, number_value, data_type, created_at) VALUES
  ('e0000000-0000-4000-8000-000000000002', 'b0000000-0000-4000-8000-000000000002', 'd0000000-0000-4000-8000-000000000006', 'revenue', '49.9000', 49.9, 2, '2024-06-02 09:01:00+00');
INSERT INTO session_data (session_data_id, website_id, session_id, data_key, string_value, data_type, created_at) VALUES
  ('f0000000-0000-4000-8000-000000000001', 'b0000000-0000-4000-8000-000000000002', 'c0000000-0000-4000-8000-000000000003', 'plan', 'pro', 1, '2024-06-02 09:00:10+00');
