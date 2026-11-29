begin;

-- event_hosts SELECT already consults contests, so its RLS cannot be expanded
-- inside the contests UPDATE policy. Resolve just the caller's role here.
create or replace function contest_private.is_event_manager(p_contest_id uuid)
returns boolean
language sql stable security definer
set search_path = ''
as $$
  select exists (
    select 1
    from public.event_hosts as h
    where h.contest_id = p_contest_id
      and h.user_id = (select auth.uid())
      and h.role = 'manager'
  );
$$;

revoke all on function contest_private.is_event_manager(uuid) from public, anon;
grant execute on function contest_private.is_event_manager(uuid) to authenticated;

alter policy contests_event_manager_update on public.contests
  using (contest_private.is_event_manager(id))
  with check (contest_private.is_event_manager(id));

commit;
