begin;
select plan(11);

update private.trial_reminder_cutover
set short_trials_from = '2026-11-30 00:00:00+00';

insert into stripe.customers (id, email, name, invoice_settings, default_source)
values
  ('cus_timing_seven', 'seven@example.com', null, '{}'::jsonb, null),
  ('cus_timing_five', 'five@example.com', null, '{}'::jsonb, null),
  ('cus_timing_short', 'short@example.com', null, '{}'::jsonb, null),
  ('cus_timing_thirty', 'thirty@example.com', null, '{}'::jsonb, null),
  ('cus_timing_legacy', 'legacy@example.com', null, '{}'::jsonb, null);

insert into stripe.subscriptions (
  id,
  customer,
  status,
  trial_start,
  trial_end,
  default_payment_method
)
select
  'sub_timing_' || length_name,
  'cus_timing_' || length_name,
  'trialing',
  to_jsonb(extract(epoch from started_at)::bigint),
  to_jsonb(extract(epoch from started_at + trial_length)::bigint),
  null
from (
  values
    ('seven', '2026-12-01 00:00:00+00'::timestamptz, interval '7 days'),
    ('five', '2026-12-01 00:00:00+00'::timestamptz, interval '5 days'),
    (
      'short',
      '2026-12-01 00:00:00+00'::timestamptz,
      interval '5 days' - interval '1 second'
    ),
    ('thirty', '2026-12-01 00:00:00+00'::timestamptz, interval '30 days'),
    ('legacy', '2026-11-29 00:00:00+00'::timestamptz, interval '7 days')
) as trial (length_name, started_at, trial_length);

select results_eq(
  $$
  select subscription_id
  from public.list_due_trial_reminders(
    '2026-11-29 00:00:00+00'::timestamptz,
    82800
  )
  where subscription_id like 'sub_timing_%'
  $$,
  array['sub_timing_legacy'::text],
  'A trial that started before the cutover keeps the old anchor'
);

select is_empty(
  $$
  select subscription_id
  from public.list_due_trial_reminders(
    '2026-11-30 00:00:00+00'::timestamptz,
    82800
  )
  where subscription_id like 'sub_timing_%'
  $$,
  'A trial that started before the cutover gets no second reminder on day 1'
);

select is_empty(
  $$
  select subscription_id
  from public.list_due_trial_reminders(
    '2026-12-01 00:00:00+00'::timestamptz,
    82800
  )
  where subscription_id like 'sub_timing_%'
  $$,
  'A 7-day trial gets no reminder when it starts'
);

select is_empty(
  $$
  select subscription_id
  from public.list_due_trial_reminders(
    '2026-12-01 23:59:59+00'::timestamptz,
    82800
  )
  where subscription_id like 'sub_timing_%'
  $$,
  'No short-trial reminder within 24 hours of the start'
);

select results_eq(
  $$
  select subscription_id
  from public.list_due_trial_reminders(
    '2026-12-02 00:00:00+00'::timestamptz,
    82800
  )
  where subscription_id like 'sub_timing_%'
  $$,
  array['sub_timing_five'::text, 'sub_timing_seven'::text],
  'Short trials are due 24 hours after the start'
);

select results_eq(
  $$
  select subscription_id
  from public.list_due_trial_reminders(
    '2026-12-02 22:59:59+00'::timestamptz,
    82800
  )
  where subscription_id like 'sub_timing_%'
  $$,
  array['sub_timing_five'::text, 'sub_timing_seven'::text],
  'Short-trial reminders stay due for the whole window'
);

select is_empty(
  $$
  select subscription_id
  from public.list_due_trial_reminders(
    '2026-12-02 23:00:00+00'::timestamptz,
    82800
  )
  where subscription_id like 'sub_timing_%'
  $$,
  'Short-trial reminders leave the window after 23 hours'
);

select is_empty(
  $$
  select subscription_id
  from public.list_due_trial_reminders(
    '2026-12-04 00:00:00+00'::timestamptz,
    82800
  )
  where subscription_id like 'sub_timing_%'
  $$,
  'A 7-day trial gets no reminder alongside the Stripe 3-day email'
);

select is_empty(
  $$
  select subscription_id
  from public.list_due_trial_reminders(
    '2026-12-23 23:59:59+00'::timestamptz,
    82800
  )
  where subscription_id like 'sub_timing_%'
  $$,
  'A 30-day trial is not due one second early'
);

select results_eq(
  $$
  select subscription_id
  from public.list_due_trial_reminders(
    '2026-12-24 00:00:00+00'::timestamptz,
    82800
  )
  where subscription_id like 'sub_timing_%'
  $$,
  array['sub_timing_thirty'::text],
  'A 30-day trial is still due 7 days before the end'
);

select is_empty(
  $$
  select subscription_id
  from public.list_due_trial_reminders(
    '2026-12-24 23:00:00+00'::timestamptz,
    82800
  )
  where subscription_id like 'sub_timing_%'
  $$,
  'A 30-day trial leaves the window after 23 hours'
);

select * from finish();
rollback;
