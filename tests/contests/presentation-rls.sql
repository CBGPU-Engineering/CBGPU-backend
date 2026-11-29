-- Run from the repository root against a disposable PostgreSQL database.
\set ON_ERROR_STOP on
create role anon;
create role authenticated;
create schema auth;
create schema contest_private;
grant usage on schema auth, contest_private to authenticated;

create function auth.uid() returns uuid language sql stable
as $$ select nullif(current_setting('request.jwt.claim.sub', true), '')::uuid $$;

create table public.contests (id uuid primary key, host_id uuid, description text);
create table public.event_hosts (contest_id uuid references public.contests(id), user_id uuid, role text, show_public boolean);
grant select, update(description) on public.contests to authenticated;
grant select on public.event_hosts to authenticated;
alter table public.contests enable row level security;
alter table public.event_hosts enable row level security;

create policy contests_read on public.contests for select to authenticated using (true);
create policy contests_host_update on public.contests for update to authenticated
  using (host_id = (select auth.uid())) with check (host_id = (select auth.uid()));
create policy contests_event_manager_update on public.contests for update to authenticated
  using (exists (select 1 from public.event_hosts h where h.contest_id=contests.id and h.user_id=(select auth.uid()) and h.role='manager'))
  with check (exists (select 1 from public.event_hosts h where h.contest_id=contests.id and h.user_id=(select auth.uid()) and h.role='manager'));
create policy event_hosts_read on public.event_hosts for select to authenticated
  using (user_id = (select auth.uid()) or show_public or exists (
    select 1 from public.contests c where c.id=event_hosts.contest_id and c.host_id=(select auth.uid())
  ));
create policy fresh_identity_read on public.contests as restrictive for select to authenticated
  using ((select auth.uid()) is not null);
create policy fresh_identity_read on public.event_hosts as restrictive for select to authenticated
  using ((select auth.uid()) is not null);
create policy fresh_identity_update on public.contests as restrictive for update to authenticated
  using (current_setting('fixture.session_valid', true) = 'true')
  with check (current_setting('fixture.session_valid', true) = 'true');

insert into public.contests values
  ('10000000-0000-4000-8000-000000000001','10000000-0000-4000-8000-000000000000','Original'),
  ('10000000-0000-4000-8000-000000000002','10000000-0000-4000-8000-000000000000','Another contest');
insert into public.event_hosts values
  ('10000000-0000-4000-8000-000000000001','10000000-0000-4000-8000-000000000003','manager',false),
  ('10000000-0000-4000-8000-000000000001','10000000-0000-4000-8000-000000000004','checkin',false);

set role authenticated;
set request.jwt.claim.sub = '10000000-0000-4000-8000-000000000000';
set fixture.session_valid = 'true';
do $$
declare saved uuid;
begin
  update public.contests set description = 'Must fail' where id = '10000000-0000-4000-8000-000000000001' returning id into saved;
  raise exception 'Expected the original RLS recursion';
exception when invalid_object_definition then
  if sqlerrm not like 'infinite recursion detected%' then raise; end if;
end;
$$;
reset role;

\ir ../../supabase/migrations/20261129122200_fix_contest_manager_update_recursion.sql

set role authenticated;
do $$
declare
  saved text;
  contest_id constant uuid := '10000000-0000-4000-8000-000000000001';
begin
  update public.contests set description='Owner description' where id=contest_id returning description into saved;
  if saved is distinct from 'Owner description' then raise exception 'Owner save failed'; end if;

  perform set_config('request.jwt.claim.sub','10000000-0000-4000-8000-000000000003',true);
  update public.contests set description='Manager description' where id=contest_id returning description into saved;
  if saved is distinct from 'Manager description' then raise exception 'Manager save failed'; end if;
  update public.contests set description='Denied' where id='10000000-0000-4000-8000-000000000002';
  if found then raise exception 'Cross-contest manager write allowed'; end if;

  perform set_config('fixture.session_valid','false',true);
  update public.contests set description='Denied' where id=contest_id;
  if found then raise exception 'Stale session write allowed'; end if;
  perform set_config('fixture.session_valid','true',true);

  perform set_config('request.jwt.claim.sub','10000000-0000-4000-8000-000000000004',true);
  update public.contests set description='Denied' where id=contest_id;
  if found then raise exception 'Check-in-only write allowed'; end if;

  perform set_config('request.jwt.claim.sub','10000000-0000-4000-8000-000000000005',true);
  update public.contests set description='Denied' where id=contest_id;
  if found then raise exception 'Unrelated account write allowed'; end if;
end;
$$;
reset role;

do $$
begin
  if has_function_privilege('anon','contest_private.is_event_manager(uuid)','EXECUTE') then
    raise exception 'Anonymous manager check allowed';
  end if;
end;
$$;
