begin;
select plan(54);

select tests.create_supabase_user('enrollment_owner', 'enrollment-owner@example.com');
select tests.create_supabase_user('enrollment_other', 'enrollment-other@example.com');

insert into public.workspaces (id, owner_user_id, kind, name)
values ('04000000-0000-4000-8000-000000000001', tests.get_supabase_uid('enrollment_owner'), 'shared', 'Enrollment Team');
insert into public.workspace_memberships (workspace_id, user_id, role)
values ('04000000-0000-4000-8000-000000000001', tests.get_supabase_uid('enrollment_owner'), 'owner');
select tests.enable_workspace_plan('04000000-0000-4000-8000-000000000001');

-- register(user, fingerprint, name, platform, public key, commitment, pickup token, replace)
create function pg_temp.register(p_fingerprint text, p_public_key text, p_commitment text, p_pickup_token text)
returns setof record
language sql
as $$
  select allowed, requires_existing_key, conflict, request_id, enrollment_status,
    approver_public_key, ephemeral_public_key, nonce, ciphertext, device_count
  from public.register_e2ee_device_enrollment(
    tests.get_supabase_uid('enrollment_owner'),
    p_fingerprint,
    'First Mac',
    'macos',
    p_public_key,
    p_commitment,
    p_pickup_token,
    null
  );
$$;

select ok(
  not has_table_privilege(
    'authenticated',
    'public.e2ee_device_enrollment_requests',
    'SELECT'
  )
    and has_table_privilege(
      'service_role',
      'public.e2ee_device_enrollment_requests',
      'SELECT'
    )
    and not has_function_privilege(
      'authenticated',
      'public.register_e2ee_device_enrollment(uuid, text, text, text, text, text, text, text)',
      'EXECUTE'
    )
    and has_function_privilege(
      'service_role',
      'public.register_e2ee_device_enrollment(uuid, text, text, text, text, text, text, text)',
      'EXECUTE'
    )
    and not has_function_privilege(
      'authenticated',
      'public.start_e2ee_device_enrollment_approval(uuid, uuid, text)',
      'EXECUTE'
    )
    and not has_function_privilege(
      'authenticated',
      'public.reveal_e2ee_device_enrollment_nonce(uuid, uuid, text, text)',
      'EXECUTE'
    )
    and not has_function_privilege(
      'authenticated',
      'public.deny_e2ee_device_enrollment(uuid, uuid)',
      'EXECUTE'
    )
    and not has_function_privilege(
      'authenticated',
      'public.seal_e2ee_device_enrollment(uuid, uuid, text, text, text)',
      'EXECUTE'
    )
    and not has_function_privilege(
      'authenticated',
      'public.consume_e2ee_device_enrollment(uuid, uuid, text, text)',
      'EXECUTE'
    )
    and not has_function_privilege(
      'authenticated',
      'public.rename_sync_device(uuid, text, text)',
      'EXECUTE'
    )
    and has_function_privilege(
      'service_role',
      'public.rename_sync_device(uuid, text, text)',
      'EXECUTE'
    ),
  'Enrollment rows and RPCs are restricted to trusted service code'
);

select ok(
  not has_function_privilege(
    'anon',
    'public.register_e2ee_device_enrollment(uuid, text, text, text, text)',
    'EXECUTE'
  )
    and not has_function_privilege(
      'authenticated',
      'public.register_e2ee_device_enrollment(uuid, text, text, text, text)',
      'EXECUTE'
    )
    and not exists (
      select 1
      from pg_proc as proc
      cross join lateral aclexplode(
        coalesce(proc.proacl, acldefault('f', proc.proowner))
      ) as acl
      where proc.oid = 'public.register_e2ee_device_enrollment(uuid, text, text, text, text)'::regprocedure
        and acl.grantee = 0
        and acl.privilege_type = 'EXECUTE'
    )
    and has_function_privilege(
      'service_role',
      'public.register_e2ee_device_enrollment(uuid, text, text, text, text)',
      'EXECUTE'
    ),
  'The registration entry point for the previous API stays restricted to trusted service code'
);

select tests.authenticate_as_service_role();

select is(
  (
    select requires_existing_key
    from pg_temp.register('device-0001', rpad('A', 43, 'A'), rpad('K', 43, 'K'), rpad('T', 43, 'T'))
      as (allowed boolean, requires_existing_key boolean, conflict boolean, request_id uuid,
        enrollment_status text, approver_public_key text, ephemeral_public_key text, nonce text,
        ciphertext text, device_count bigint)
  ),
  true,
  'A first device must establish the account recovery identity'
);

select ok(
  (
    select requires_existing_key and not upgrade_required
    from public.register_e2ee_device_enrollment(
      tests.get_supabase_uid('enrollment_owner'), 'device-0009', 'Old Phone', null,
      rpad('O', 43, 'O'), null, null, null
    )
  ),
  'A client without explicit approval can still set up the first device'
);

select ok(
  (
    select requires_existing_key and not allowed
    from public.register_e2ee_device_enrollment(
      tests.get_supabase_uid('enrollment_owner'), 'device-0008', 'Old Mac',
      rpad('L', 43, 'L'), null
    )
  ),
  'The previous API can still set up the first device'
);

select is(
  (
    select key_id
    from public.claim_personal_workspace_e2ee_key(
      tests.get_supabase_uid('enrollment_owner'),
      'abcdefghijklmnopqrstuv'
    )
  ),
  'abcdefghijklmnopqrstuv',
  'The first device establishes the recovery identity'
);

select ok(
  (
    select upgrade_required and not allowed and not requires_existing_key and request_id is null
    from public.register_e2ee_device_enrollment(
      tests.get_supabase_uid('enrollment_owner'), 'device-0009', 'Old Phone', null,
      rpad('O', 43, 'O'), null, null, null
    )
  )
    and not exists (
      select 1
      from public.e2ee_device_enrollment_requests
      where device_fingerprint = 'device-0009'
    ),
  'A client without explicit approval must update to join an account with a recovery key'
);

select ok(
  (
    select not allowed and not requires_existing_key and request_id is null
    from public.register_e2ee_device_enrollment(
      tests.get_supabase_uid('enrollment_owner'), 'device-0008', 'Old Mac',
      rpad('L', 43, 'L'), null
    )
  )
    and not exists (
      select 1
      from public.e2ee_device_enrollment_requests
      where device_fingerprint = 'device-0008'
    ),
  'The previous API registers no request for an account with a recovery key'
);

select throws_ok(
  $$
    select *
    from public.register_e2ee_device_enrollment(
      tests.get_supabase_uid('enrollment_owner'), 'device-0009', 'Old Phone', 'ios',
      rpad('O', 43, 'O'), rpad('K', 43, 'K'), null, null
    )
  $$,
  '22023',
  'E2EE device enrollment is invalid',
  'A commitment needs its pickup token'
);

create temporary view enrollment_poll as
select *
from pg_temp.register('device-0001', rpad('A', 43, 'A'), rpad('K', 43, 'K'), rpad('T', 43, 'T'))
  as (allowed boolean, requires_existing_key boolean, conflict boolean, request_id uuid,
    enrollment_status text, approver_public_key text, ephemeral_public_key text, nonce text,
    ciphertext text, device_count bigint);

create temporary table enrollment_test_state as
select request_id from enrollment_poll;

select results_eq(
  $$select allowed, requires_existing_key, conflict, enrollment_status, approver_public_key, device_count from enrollment_poll$$,
  $$values (true, false, false, 'pending'::text, null::text, 1::bigint)$$,
  'Registration is idempotent and occupies one device slot'
);

select is(
  (select request_id from enrollment_poll),
  (select request_id from enrollment_test_state),
  'Idempotent registration preserves the request identifier'
);

select is(
  (
    select result
    from public.seal_e2ee_device_enrollment(
      tests.get_supabase_uid('enrollment_owner'),
      (select request_id from enrollment_test_state),
      rpad('E', 43, 'E'),
      rpad('N', 32, 'N'),
      rpad('C', 100, 'C')
    )
  ),
  'conflict',
  'A request cannot be sealed before the verification exchange'
);

select is(
  (
    select result
    from public.reveal_e2ee_device_enrollment_nonce(
      tests.get_supabase_uid('enrollment_owner'),
      (select request_id from enrollment_test_state),
      rpad('T', 43, 'T'),
      rpad('R', 43, 'R')
    )
  ),
  'conflict',
  'The requesting device cannot reveal its nonce before an approver adds one'
);

select is(
  (
    select result
    from public.start_e2ee_device_enrollment_approval(
      tests.get_supabase_uid('enrollment_other'),
      (select request_id from enrollment_test_state),
      rpad('P', 43, 'P')
    )
  ),
  'unavailable',
  'Another account cannot start approving an enrollment request'
);

select is(
  (
    select result
    from public.start_e2ee_device_enrollment_approval(
      tests.get_supabase_uid('enrollment_owner'),
      (select request_id from enrollment_test_state),
      rpad('P', 43, 'P')
    )
  ),
  'started',
  'An approving device adds its nonce once the request is fixed'
);

select is(
  (
    select result
    from public.start_e2ee_device_enrollment_approval(
      tests.get_supabase_uid('enrollment_owner'),
      (select request_id from enrollment_test_state),
      rpad('Q', 43, 'Q')
    )
  ),
  'conflict',
  'A second approving device cannot replace the first approver key'
);

select is(
  (select approver_public_key from enrollment_poll),
  rpad('P', 43, 'P'),
  'The requesting device receives the approver key when it polls'
);

select is(
  (
    select result
    from public.reveal_e2ee_device_enrollment_nonce(
      tests.get_supabase_uid('enrollment_owner'),
      (select request_id from enrollment_test_state),
      rpad('Z', 43, 'Z'),
      rpad('R', 43, 'R')
    )
  ),
  'unavailable',
  'Only the enrollment key holder can reveal the requester nonce'
);

select is(
  (
    select result
    from public.reveal_e2ee_device_enrollment_nonce(
      tests.get_supabase_uid('enrollment_owner'),
      (select request_id from enrollment_test_state),
      rpad('T', 43, 'T'),
      rpad('R', 43, 'R')
    )
  ),
  'revealed',
  'The requesting device reveals its nonce after the approver key'
);

select is(
  (
    select result
    from public.reveal_e2ee_device_enrollment_nonce(
      tests.get_supabase_uid('enrollment_owner'),
      (select request_id from enrollment_test_state),
      rpad('T', 43, 'T'),
      rpad('S', 43, 'S')
    )
  ),
  'conflict',
  'A revealed nonce cannot be replaced'
);

select is(
  (
    select result
    from public.seal_e2ee_device_enrollment(
      tests.get_supabase_uid('enrollment_other'),
      (select request_id from enrollment_test_state),
      rpad('E', 43, 'E'),
      rpad('N', 32, 'N'),
      rpad('C', 100, 'C')
    )
  ),
  'unavailable',
  'Another account cannot seal an enrollment request'
);

select is(
  (
    select result
    from public.seal_e2ee_device_enrollment(
      tests.get_supabase_uid('enrollment_owner'),
      (select request_id from enrollment_test_state),
      rpad('E', 43, 'E'),
      rpad('N', 32, 'N'),
      rpad('C', 100, 'C')
    )
  ),
  'conflict',
  'A package must be sealed by the approver key the requesting device verified'
);

select is(
  (
    select result
    from public.seal_e2ee_device_enrollment(
      tests.get_supabase_uid('enrollment_owner'),
      (select request_id from enrollment_test_state),
      rpad('P', 43, 'P'),
      rpad('N', 32, 'N'),
      rpad('C', 100, 'C')
    )
  ),
  'sealed',
  'An approving device can publish an opaque package after verification'
);

select is(
  (
    select result
    from public.seal_e2ee_device_enrollment(
      tests.get_supabase_uid('enrollment_owner'),
      (select request_id from enrollment_test_state),
      rpad('F', 43, 'F'),
      rpad('O', 32, 'O'),
      rpad('D', 100, 'D')
    )
  ),
  'conflict',
  'A sealed package cannot be replaced'
);

select results_eq(
  $$select enrollment_status, ephemeral_public_key, nonce, ciphertext from enrollment_poll$$,
  format(
    $$values ('sealed'::text, %L::text, %L::text, %L::text)$$,
    rpad('P', 43, 'P'),
    rpad('N', 32, 'N'),
    rpad('C', 100, 'C')
  ),
  'The requesting device can poll the same sealed package'
);

select results_eq(
  $$
    select allowed, conflict, request_id, ciphertext
    from pg_temp.register('device-0001', rpad('A', 43, 'A'), rpad('K', 43, 'K'), rpad('Z', 43, 'Z'))
      as (allowed boolean, requires_existing_key boolean, conflict boolean, request_id uuid,
        enrollment_status text, approver_public_key text, ephemeral_public_key text, nonce text,
        ciphertext text, device_count bigint)
  $$,
  $$values (false, true, null::uuid, null::text)$$,
  'Re-posting the same key without its pickup token never returns the sealed package'
);

select is(
  (
    select consumed
    from public.consume_e2ee_device_enrollment(
      tests.get_supabase_uid('enrollment_owner'),
      (select request_id from enrollment_test_state),
      'wrong-device',
      rpad('A', 43, 'A')
    )
  ),
  false,
  'A different device cannot acknowledge the package'
);

select is(
  (
    select consumed
    from public.consume_e2ee_device_enrollment(
      tests.get_supabase_uid('enrollment_owner'),
      (select request_id from enrollment_test_state),
      'device-0001',
      rpad('A', 43, 'A')
    )
  ),
  true,
  'The requesting device can acknowledge an imported package'
);

select ok(
  (
    select consumed_at is not null
      and ephemeral_public_key is null
      and nonce is null
      and ciphertext is null
    from public.e2ee_device_enrollment_requests
    where id = (select request_id from enrollment_test_state)
  ),
  'Acknowledgement clears the relayed ciphertext'
);

select is(
  (
    select consumed
    from public.consume_e2ee_device_enrollment(
      tests.get_supabase_uid('enrollment_owner'),
      (select request_id from enrollment_test_state),
      'device-0001',
      rpad('A', 43, 'A')
    )
  ),
  true,
  'Acknowledgement is idempotent'
);

select results_eq(
  format(
    $$
      select request_id <> %L::uuid, enrollment_status, device_count
      from enrollment_poll
    $$,
    (select request_id from enrollment_test_state)
  ),
  $$values (true, 'pending'::text, 1::bigint)$$,
  'Registration replaces an acknowledged package with a fresh request'
);

select results_eq(
  format(
    $$
      select allowed, device_count
      from public.claim_sync_device(%L, 'device-0001', 'Renamed Mac')
    $$,
    tests.get_supabase_uid('enrollment_owner')
  ),
  $$values (true, 1::bigint)$$,
  'Credential exchange converts the reserved slot into an active device'
);

select ok(
  exists (
    select 1
    from public.sync_devices
    where user_id = tests.get_supabase_uid('enrollment_owner')
      and device_fingerprint = 'device-0001'
  )
    and not exists (
      select 1
      from public.e2ee_device_enrollment_requests
      where id = (select request_id from enrollment_test_state)
    ),
  'Conversion removes the enrollment mailbox row'
);

select is(
  public.rename_sync_device(
    tests.get_supabase_uid('enrollment_owner'),
    'device-0001',
    'Desk Mac'
  ),
  true,
  'A device can be renamed through the trusted account-scoped RPC'
);

select is(
  (
    select device_name
    from public.sync_devices
    where user_id = tests.get_supabase_uid('enrollment_owner')
      and device_fingerprint = 'device-0001'
  ),
  'Desk Mac',
  'The renamed device name is stored with the account'
);

select is(
  (
    with claimed as materialized (
      select *
      from public.claim_sync_device(
        tests.get_supabase_uid('enrollment_owner'),
        'device-0001',
        'Automatic Hostname'
      )
    )
    select device.device_name
    from public.sync_devices as device
    cross join claimed
    where device.user_id = tests.get_supabase_uid('enrollment_owner')
      and device.device_fingerprint = 'device-0001'
  ),
  'Desk Mac',
  'Credential refreshes preserve a user-assigned device name'
);

do $$
declare
  ordinal integer;
begin
  for ordinal in 2..5 loop
    perform *
    from public.claim_sync_device(
      tests.get_supabase_uid('enrollment_owner'),
      'device-000' || ordinal::text,
      'Device ' || ordinal::text
    );
  end loop;
end;
$$;

select results_eq(
  format(
    $$
      select allowed, enrollment_status, device_count
      from public.register_e2ee_device_enrollment(
        %L,
        'device-0001',
        'Reinstalled Mac',
        'macos',
        %L,
        rpad('K', 43, 'K'),
        rpad('U', 43, 'U'),
        'device-0002'
      )
    $$,
    tests.get_supabase_uid('enrollment_owner'),
    rpad('R', 43, 'R')
  ),
  $$values (true, 'pending'::text, 5::bigint)$$,
  'An existing device can re-enroll without consuming another slot'
);

select ok(
  exists (
    select 1
    from public.sync_devices
    where user_id = tests.get_supabase_uid('enrollment_owner')
      and device_fingerprint = 'device-0002'
  ),
  'Re-enrolling an existing device does not replace another device'
);

select results_eq(
  format(
    $$
      select allowed, device_count
      from public.register_e2ee_device_enrollment(%L, 'device-0006', 'Sixth Mac', 'macos', %L, rpad('K', 43, 'K'), rpad('V', 43, 'V'), null)
    $$,
    tests.get_supabase_uid('enrollment_owner'),
    rpad('B', 43, 'B')
  ),
  $$values (true, 6::bigint)$$,
  'Accounts can enroll beyond five devices without a device cap'
);

select results_eq(
  format(
    $$
      select allowed, enrollment_status, device_count
      from public.register_e2ee_device_enrollment(
        %L,
        'device-0007',
        'Seventh Mac',
        'macos',
        %L,
        rpad('K', 43, 'K'),
        rpad('W', 43, 'W'),
        'device-0002'
      )
    $$,
    tests.get_supabase_uid('enrollment_owner'),
    rpad('C', 43, 'C')
  ),
  $$values (true, 'pending'::text, 6::bigint)$$,
  'Explicit replacement removes the target device while reserving the new slot'
);

select ok(
  not exists (
    select 1
    from public.sync_devices
    where user_id = tests.get_supabase_uid('enrollment_owner')
      and device_fingerprint = 'device-0002'
  )
    and exists (
      select 1
      from public.e2ee_device_enrollment_requests
      where user_id = tests.get_supabase_uid('enrollment_owner')
        and device_fingerprint = 'device-0007'
    ),
  'Replacement removes the old device and reserves the new slot'
);

update public.e2ee_device_enrollment_requests
set created_at = now() - interval '2 days',
    expires_at = now() - interval '1 day'
where user_id = tests.get_supabase_uid('enrollment_owner')
  and device_fingerprint = 'device-0007';

select results_eq(
  format(
    $$
      select allowed, device_count
      from public.register_e2ee_device_enrollment(%L, 'device-0008', 'Eighth Mac', 'macos', %L, rpad('K', 43, 'K'), rpad('X', 43, 'X'), null)
    $$,
    tests.get_supabase_uid('enrollment_owner'),
    rpad('G', 43, 'G')
  ),
  $$values (true, 6::bigint)$$,
  'Expired requests no longer count as occupied devices'
);

select lives_ok(
  format(
    $$
      select public.remove_sync_device(%L, 'device-0008')
    $$,
    tests.get_supabase_uid('enrollment_owner')
  ),
  'Removing a device also removes its pending enrollment'
);

select is(
  (
    select count(*)
    from (
      select device_fingerprint
      from public.sync_devices
      where user_id = tests.get_supabase_uid('enrollment_owner')
      union
      select device_fingerprint
      from public.e2ee_device_enrollment_requests
      where user_id = tests.get_supabase_uid('enrollment_owner')
        and expires_at > now()
    ) as occupied_slots
  ),
  5::bigint,
  'Removing a pending device immediately frees the slot'
);


create temporary table denial_state as
select request_id
from pg_temp.register('device-0090', rpad('H', 43, 'H'), rpad('K', 43, 'K'), rpad('J', 43, 'J'))
  as (allowed boolean, requires_existing_key boolean, conflict boolean, request_id uuid,
    enrollment_status text, approver_public_key text, ephemeral_public_key text, nonce text,
    ciphertext text, device_count bigint);

select public.start_e2ee_device_enrollment_approval(
  tests.get_supabase_uid('enrollment_owner'),
  (select request_id from denial_state),
  rpad('P', 43, 'P')
);

select results_eq(
  $$
    select request_id, enrollment_status, approver_public_key
    from pg_temp.register('device-0090', rpad('H', 43, 'H'), rpad('L', 43, 'L'), rpad('J', 43, 'J'))
      as (allowed boolean, requires_existing_key boolean, conflict boolean, request_id uuid,
        enrollment_status text, approver_public_key text, ephemeral_public_key text, nonce text,
        ciphertext text, device_count bigint)
  $$,
  $$select request_id, 'pending'::text, null::text from denial_state$$,
  'A new commitment from the requesting device restarts the approval'
);

select is(
  (
    select result
    from public.deny_e2ee_device_enrollment(
      tests.get_supabase_uid('enrollment_owner'),
      (select request_id from denial_state)
    )
  ),
  'denied',
  'An approving device can deny a request'
);

select is(
  (
    select enrollment_status
    from pg_temp.register('device-0090', rpad('H', 43, 'H'), rpad('L', 43, 'L'), rpad('J', 43, 'J'))
      as (allowed boolean, requires_existing_key boolean, conflict boolean, request_id uuid,
        enrollment_status text, approver_public_key text, ephemeral_public_key text, nonce text,
        ciphertext text, device_count bigint)
  ),
  'denied',
  'The requesting device learns that its request was denied'
);

select is(
  (
    select result
    from public.start_e2ee_device_enrollment_approval(
      tests.get_supabase_uid('enrollment_owner'),
      (select request_id from denial_state),
      rpad('P', 43, 'P')
    )
  ),
  'conflict',
  'A denied request cannot be approved'
);

select is(
  (
    select result
    from public.reveal_e2ee_device_enrollment_nonce(
      tests.get_supabase_uid('enrollment_owner'),
      (select request_id from denial_state),
      rpad('J', 43, 'J'),
      rpad('R', 43, 'R')
    )
  ),
  'unavailable',
  'A denied request accepts no requester nonce'
);

select throws_ok(
  format(
    $$
      update public.e2ee_device_enrollment_requests
      set sealed_at = now(),
          ephemeral_public_key = %L,
          nonce = %L,
          ciphertext = %L
      where id = %L
    $$,
    rpad('E', 43, 'E'),
    rpad('N', 32, 'N'),
    rpad('C', 100, 'C'),
    (select request_id from denial_state)
  ),
  '23514',
  null,
  'The table refuses a package on a denied or unverified request'
);

select is(
  (
    select enrollment_status
    from pg_temp.register('device-0090', rpad('I', 43, 'I'), rpad('K', 43, 'K'), rpad('M', 43, 'M'))
      as (allowed boolean, requires_existing_key boolean, conflict boolean, request_id uuid,
        enrollment_status text, approver_public_key text, ephemeral_public_key text, nonce text,
        ciphertext text, device_count bigint)
  ),
  'pending',
  'A denied device can ask again with a new enrollment key'
);

create temporary table sealed_restart_state as
select request_id
from pg_temp.register('device-0091', rpad('G', 43, 'G'), rpad('K', 43, 'K'), rpad('W', 43, 'W'))
  as (allowed boolean, requires_existing_key boolean, conflict boolean, request_id uuid,
    enrollment_status text, approver_public_key text, ephemeral_public_key text, nonce text,
    ciphertext text, device_count bigint);

select public.start_e2ee_device_enrollment_approval(
  tests.get_supabase_uid('enrollment_owner'),
  (select request_id from sealed_restart_state),
  rpad('P', 43, 'P')
);
select public.reveal_e2ee_device_enrollment_nonce(
  tests.get_supabase_uid('enrollment_owner'),
  (select request_id from sealed_restart_state),
  rpad('W', 43, 'W'),
  rpad('R', 43, 'R')
);
select is(
  (
    select result
    from public.seal_e2ee_device_enrollment(
      tests.get_supabase_uid('enrollment_owner'),
      (select request_id from sealed_restart_state),
      rpad('P', 43, 'P'),
      rpad('N', 32, 'N'),
      rpad('C', 100, 'C')
    )
  ),
  'sealed',
  'The restarting device has a sealed package waiting'
);

select results_eq(
  $$
    select enrollment_status, ciphertext
    from pg_temp.register('device-0091', rpad('G', 43, 'G'), rpad('K', 43, 'K'), rpad('W', 43, 'W'))
      as (allowed boolean, requires_existing_key boolean, conflict boolean, request_id uuid,
        enrollment_status text, approver_public_key text, ephemeral_public_key text, nonce text,
        ciphertext text, device_count bigint)
  $$,
  format($$values ('sealed'::text, %L::text)$$, rpad('C', 100, 'C')),
  'Polling with the same commitment keeps the sealed package'
);

select results_eq(
  $$
    select request_id, enrollment_status, approver_public_key, ciphertext
    from pg_temp.register('device-0091', rpad('G', 43, 'G'), rpad('L', 43, 'L'), rpad('W', 43, 'W'))
    as (allowed boolean, requires_existing_key boolean, conflict boolean, request_id uuid,
      enrollment_status text, approver_public_key text, ephemeral_public_key text, nonce text,
      ciphertext text, device_count bigint)
  $$,
  $$select request_id, 'pending'::text, null::text, null::text from sealed_restart_state$$,
  'A new commitment discards a package the requesting device has not opened'
);

select * from finish();
rollback;
