"""All database reads/writes and decisions. No MQTT in here.

The node decides when a schedule is due. We decide whose turn it is, and hold
run-now, stop and cancel requests until they can be delivered.
"""

import math
from datetime import date, datetime, timedelta
from typing import Any

from django.db import transaction
from django.db.models import Q
from django.utils import timezone

from .models import Run, Schedule, Zone

UNKNOWN_RUN_S = 3600  # estimate until the node says how long a run is
MAX_WAIT_S = 3600  # the node sleeps no longer than this
ASK_EARLY = timedelta(minutes=3)  # how early a node may ask about a schedule
START_EARLY = timedelta(seconds=30)  # go-ahead this early rather than another wait
# Long enough for every zone to have its turn
LOOKBACK = timedelta(hours=12)  # how late a node may ask about a schedule
PENDING_EXPIRY = timedelta(hours=12)
RUN_MARGIN = timedelta(minutes=3)  # slack before a silent run is "failed"
SENT_HOLD = timedelta(seconds=30)  # time a node has to confirm a run
QUEUE_MARGIN = timedelta(seconds=30)  # gap between two zones in the queue
RETRY_LATE = timedelta(seconds=60)  # later than this, others stop waiting behind it
KEEP_PLACE = timedelta(minutes=10)  # later than this, a node has lost its place
RESEND_GUARD = timedelta(seconds=5)
FINISH_SLACK_S = 15  # the node's sleep clock is not exact

S = Run.Status
K = Run.Kind
ACTIVE = [S.PENDING, S.IN_PROGRESS]
HANDLED = [S.IN_PROGRESS, S.COMPLETED, S.SKIPPED, S.STOPPED]

Command = str | dict[str, Any]


def seen(device_id: str) -> Zone:
    """Note that a node has just spoken, creating its zone the first time."""
    zone, _ = Zone.objects.get_or_create(device_id=device_id)
    zone.last_seen = timezone.now()
    zone.save(update_fields=["last_seen"])
    return zone


# ---------- requests from the user ----------
class Busy(Exception):
    """Run-now was asked for while something is watering."""


def holding_water(now: datetime) -> Q:
    """Runs that hold the water: going on a node, or just sent and not yet confirmed."""
    return Q(status=S.IN_PROGRESS) | Q(status=S.PENDING, sent_at__gte=now - SENT_HOLD)


def running_run() -> Run | None:
    """The run holding the water right now, in any zone. None if the water is free."""
    expire_runs()  # a node which went silent must not block run-now for ever
    return Run.objects.filter(holding_water(timezone.now())).first()


def busy_message(run: Run) -> str:
    """What to tell the user when run-now is refused."""
    return f"{run.zone} is watering. Stop it first."


def request_run(zone: Zone, duration_s: int) -> Run:
    """'Run now' for the future API. Raises Busy while anything is watering.

    A run-now still waiting to be delivered is replaced, the latest request wins.
    """
    busy = running_run()
    if busy:
        raise Busy(busy_message(busy))
    with transaction.atomic():
        zone.runs.filter(status=S.PENDING, kind=K.ON_DEMAND).delete()
        return zone.runs.create(duration_s=duration_s)


def request_stop(zone: Zone) -> bool:
    """Stop the run in progress and drop any queued run-now.

    The node is told at its next check-in. Returns False if nothing was watering
    in this zone.
    """
    zone.runs.filter(status=S.PENDING, kind=K.ON_DEMAND).delete()
    run = zone.runs.filter(status=S.IN_PROGRESS).first()
    # Tied to this run, so a late stop can't end a later one
    zone.stop_run = run.pk if run else None
    zone.save(update_fields=["stop_run"])
    return run is not None


def cancel_target(zone: Zone, now: datetime) -> datetime | None:
    """The run "cancel" would skip: one waiting its turn, else the next one."""
    if not zone.enabled:
        return None
    queued = zone.runs.filter(
        status=S.PENDING, kind=K.SCHEDULED, due_at__isnull=False
    ).first()
    if queued:
        return queued.due_at
    upcoming = next_scheduled(zone, now)
    return upcoming[0] if upcoming else None


def finish_setup(zone: Zone) -> None:
    """Let a new node leave first boot setup. It is told at its next check-in."""
    zone.setup_done = True
    zone.save(update_fields=["setup_done"])


def reply_in_setup(zone: Zone) -> list[Command]:
    """For a node in its first boot setup, which is awake and asks every few seconds.

    It gets what any waiting node gets, plus "done" once the user has finished
    setup.
    """
    commands = reply(zone, scheduled=False)
    if zone.setup_done:
        commands.append("done")
    return commands


def request_cancel(zone: Zone) -> datetime | None:
    """Skip the zone's next scheduled run.

    Returns its start time, or None if there is none. The node is told at its
    next check-in.
    """
    zone.cancel_start = cancel_target(zone, timezone.now())
    zone.save(update_fields=["cancel_start"])
    return zone.cancel_start


# ---------- schedule maths ----------
def occurrence(schedule: Schedule, day: date) -> datetime | None:
    """When this schedule starts on `day`, or None if it doesn't run that weekday."""
    if not schedule.days & (1 << day.weekday()):
        return None
    return timezone.make_aware(datetime.combine(day, schedule.start_time))


def unhandled(zone: Zone, first: datetime, last: datetime) -> list[tuple[datetime, Schedule]]:
    """Scheduled starts in [first, last] not yet run, skipped or cancelled."""
    handled = set(
        zone.runs.filter(due_at__range=(first, last), status__in=HANDLED)
        .values_list("due_at", flat=True)
    )
    day = timezone.localdate(first)
    found = []
    while day <= timezone.localdate(last):
        for s in zone.schedules.filter(enabled=True):
            start = occurrence(s, day)
            if start and first <= start <= last and start not in handled:
                found.append((start, s))
        day += timedelta(days=1)
    return sorted(found, key=lambda item: item[0])


def due_scheduled(zone: Zone, now: datetime) -> tuple[datetime, Schedule] | None:
    """The schedule a node asking now most likely means."""
    found = unhandled(zone, now - LOOKBACK, now + ASK_EARLY)
    return found[-1] if found else None


def next_scheduled(zone: Zone, now: datetime) -> tuple[datetime, Schedule] | None:
    """The zone's next scheduled start after `now` not yet skipped or cancelled."""
    found = unhandled(zone, now + timedelta(seconds=1), now + timedelta(days=8))
    return found[0] if found else None


def record_skipped(zone: Zone, start: datetime, duration_s: int) -> None:
    """Note that this occurrence won't be watered, so it isn't picked again."""
    pending = zone.runs.filter(status=S.PENDING, kind=K.SCHEDULED, due_at=start)
    if not pending.update(status=S.SKIPPED):
        zone.runs.create(
            kind=K.SCHEDULED, due_at=start, duration_s=duration_s, status=S.SKIPPED
        )


# ---------- commands ----------
def reply(zone: Zone, scheduled: bool) -> list[Command]:
    """Command for a node asking what to do (It send Wait status).
    
    **scheduled**: True if the node is waiting for a scheduled run, False if it is waiting for an on-demand run.

    There are three outcomes:
        1. The zone is disabled. Send back "cancel" if it was waiting to perform a Schedule, else nothing.
        2. The zone is enabled, but it has a cancel request. Send back "cancel".
        3. The zone is enabled, and it has a Schedule to perform.
        3.1 Water is free and the Schedule is due. Send back "run" with duration if the Run is on-demand, else just "run".
        3.2 Water is not free, or Schedule is not due. Send back a "wait" with the duration and the reason.
    """
    now = timezone.now()
    expire_runs()
    if not zone.enabled:
        target = asked_about(zone, now) if scheduled else None
        if target:
            record_skipped(zone, *target)
        return ["cancel"] if scheduled else []

    commands: list[Command] = []
    if zone.cancel_start and deliver_cancel(zone, scheduled, now):
        commands.append("cancel")
        scheduled = False

    run = zone.runs.filter(status=S.PENDING, kind=K.ON_DEMAND).first()
    if run is None and scheduled:
        run = scheduled_run(zone, now)
    if run is None or (run.sent_at and now - run.sent_at < RESEND_GUARD):
        return commands

    ready_at = free_at(zone, run, now)
    if run.due_at:
        ready_at = max(ready_at, run.due_at - START_EARLY)
    delay = math.ceil((ready_at - now).total_seconds())
    if delay <= 0:
        commands.append(send_run(run, now))
    else:
        delay = min(delay, MAX_WAIT_S)
        run.retry_at = now + timedelta(seconds=delay)
        run.save(update_fields=["retry_at"])
        # The node echoes the reason, which tells us what it still waits for
        reason = "scheduled run" if scheduled else "on demand"
        commands.append({"wait": {"duration": delay, "reason": reason}})
    return commands


def deliver_cancel(zone: Zone, scheduled: bool, now: datetime) -> bool:
    """True if "cancel" should go now. The node skips whatever is next for it,
    so only send it while that is the occurrence the user cancelled."""
    if scheduled:
        target = asked_about(zone, now)
    elif due_scheduled(zone, now):
        target = None
    else:
        upcoming = next_scheduled(zone, now)
        target = (upcoming[0], upcoming[1].duration_s) if upcoming else None
    matches = target is not None and target[0] == zone.cancel_start
    if matches:
        record_skipped(zone, *target)
    if matches or zone.cancel_start < now - LOOKBACK:  # done, or too late
        zone.cancel_start = None
        zone.save(update_fields=["cancel_start"])
    return matches


def waiting_run(zone: Zone, now: datetime) -> Run | None:
    """The scheduled run a node was told to wait for, while it keeps coming back."""
    return zone.runs.filter(
        status=S.PENDING, kind=K.SCHEDULED, retry_at__gte=now - KEEP_PLACE
    ).first()


def asked_about(zone: Zone, now: datetime) -> tuple[datetime, int] | None:
    """(set start, duration) of the run a node asking about a schedule means."""
    waiting = waiting_run(zone, now)
    if waiting and waiting.due_at:
        return waiting.due_at, waiting.duration_s
    target = due_scheduled(zone, now)
    return (target[0], target[1].duration_s) if target else None


def scheduled_run(zone: Zone, now: datetime) -> Run:
    """The zone's place in the queue. Always one: an unanswered node waters anyway."""
    # Keep the place even if the zone's next schedule has fallen due meanwhile
    waiting = waiting_run(zone, now)
    if waiting:
        return waiting
    pending = zone.runs.filter(status=S.PENDING, kind=K.SCHEDULED)
    target = due_scheduled(zone, now)
    if target is None:
        return pending.first() or zone.runs.create(
            kind=K.SCHEDULED, duration_s=UNKNOWN_RUN_S
        )
    start, schedule = target
    pending.exclude(due_at=start).update(status=S.FAILED)
    return pending.first() or zone.runs.create(
        kind=K.SCHEDULED, due_at=start, duration_s=schedule.duration_s
    )


def free_at(zone: Zone, run: Run, now: datetime) -> datetime:
    """For this particular zone who requested to run, when can it start?

    Calculated first from the in-progress zones.
    Then from zones that are told to wait for their turn.

    Priority is by kind (on-demand before scheduled) and then by request time."""
    free = now
    others = Run.objects.exclude(zone=zone)
    busy = others.filter(holding_water(now))
    for r in busy:
        end = (r.started_at or r.sent_at) + timedelta(seconds=r.duration_s)
        free = max(free, end + QUEUE_MARGIN)

    # Nodes already told to wait go first. Run-now jumps ahead of schedules.
    waiting = others.filter(status=S.PENDING, retry_at__gte=now - RETRY_LATE)
    for r in waiting.order_by("retry_at"):
        if r.kind == run.kind:
            ahead = r.pk < run.pk
        else:
            ahead = r.kind == K.ON_DEMAND
        if ahead and r.retry_at <= free + RETRY_LATE:
            free = max(free, r.retry_at) + timedelta(seconds=r.duration_s) + QUEUE_MARGIN
    return free


def send_run(run: Run, now: datetime) -> Command:
    """Mark the run as sent and build the command which starts it.

    A scheduled run carries no duration, the node has its own.
    """
    run.sent_at = now
    run.retry_at = None
    run.save(update_fields=["sent_at", "retry_at"])
    if run.kind == K.SCHEDULED:
        return {"run": {"type": "scheduled run"}}
    return {"run": {"type": "on demand", "duration": run.duration_s}}


def held_commands(zone: Zone) -> list[Command]:
    """What we have been holding for a node that is watering and now listening.

    Only "stop": nothing else may cut into a run.
    """
    run = zone.runs.filter(status=S.IN_PROGRESS).first()
    # stop_run stays set, so a lost "stop" goes again at the next check-in
    if run and zone.stop_run == run.pk:
        return ["stop"]
    return []


# ---------- reports from the node ----------
def report_in_progress(zone: Zone, duration_s: int) -> None:
    """The node has just opened its valve: mark which run that is as In-Progress.

    It may be one we sent, one the node started from its own schedule, or one we
    know nothing about, which gets a new record.
    """
    now = timezone.now()
    pending = zone.runs.filter(status=S.PENDING)
    run = pending.filter(sent_at__gte=now - SENT_HOLD * 2).order_by("-sent_at").first()
    if run is None:
        # The node started on its own
        if zone.runs.filter(status=S.IN_PROGRESS, started_at__gt=now - RESEND_GUARD):
            return  # repeated message
        run = pending.filter(kind=K.SCHEDULED).first()
    if run is None:
        target = due_scheduled(zone, now)
        run = Run(zone=zone, kind=K.SCHEDULED, due_at=target[0] if target else None)
    with transaction.atomic():
        # A run still open here is over, we only missed its "done"
        zone.runs.filter(status=S.IN_PROGRESS).update(status=S.STOPPED)
        run.status = S.IN_PROGRESS
        run.started_at = now
        run.retry_at = None
        run.duration_s = duration_s
        run.save()


def report_watering(zone: Zone, remaining_s: int) -> list[Command]:
    """A check-in during a run.

    Corrects when we expect it to end, and returns what we hold for the node.
    """
    run = zone.runs.filter(status=S.IN_PROGRESS).first()
    if run is None:
        report_in_progress(zone, remaining_s)
    else:
        # The node's own count, which corrects for its sleep clock
        elapsed = (timezone.now() - run.started_at).total_seconds()
        run.duration_s = round(elapsed) + remaining_s
        run.save(update_fields=["duration_s"])
    return held_commands(zone)


def finish(zone: Zone, cut_short: int) -> bool:
    """End the run in progress. cut_short is its status if it ended early."""
    run = zone.runs.filter(status=S.IN_PROGRESS).first()
    if run is None:
        return False
    elapsed = (timezone.now() - run.started_at).total_seconds()
    run.status = S.COMPLETED if elapsed >= run.duration_s - FINISH_SLACK_S else cut_short
    run.save(update_fields=["status"])
    return True


def report_done(zone: Zone) -> None:
    """The node says it is done: close the run.

    Completed if it ran its time, stopped if it ended early, skipped if it was
    sent a run and never started it.
    """
    if not finish(zone, S.STOPPED):
        # Told to run but never started: the node skipped it
        sent = timezone.now() - SENT_HOLD * 2
        zone.runs.filter(status=S.PENDING, sent_at__gte=sent).update(status=S.SKIPPED)


def report_idle(zone: Zone) -> None:
    """Node says it is waiting, so any in-progress run has ended."""
    finish(zone, S.FAILED)


def expire_runs() -> None:
    """Give up on runs nobody will finish.

    Queued ones the node never came back for, and running ones well past their
    end.
    """
    now = timezone.now()
    # A node still coming back for its turn keeps it, however long the queue
    Run.objects.filter(
        Q(retry_at__isnull=True) | Q(retry_at__lt=now - KEEP_PLACE),
        status=S.PENDING,
        created_at__lt=now - PENDING_EXPIRY,
    ).update(status=S.FAILED)
    for run in Run.objects.filter(status=S.IN_PROGRESS, started_at__isnull=False):
        if now > run.started_at + timedelta(seconds=run.duration_s) + RUN_MARGIN:
            Run.objects.filter(pk=run.pk, status=S.IN_PROGRESS).update(status=S.FAILED)


# ---------- settings ----------
def settings_payload(zone: Zone) -> dict[str, Any]:
    """The zone's schedules in the node's form.

    Start times are seconds after midnight, and days are counted from Sunday.
    """
    # A disabled zone gets none, as the node waters stored schedules even without us
    schedules = zone.schedules.filter(enabled=True) if zone.enabled else Schedule.objects.none()
    return {
        "schedules": [
            {
                "start": s.start_time.hour * 3600
                + s.start_time.minute * 60
                + s.start_time.second,
                # Mon=1 ... Sun=64 here, Sun=1 ... Sat=64 on the node
                "days": ((s.days << 1) & 127) | (s.days >> 6),
                "duration_s": s.duration_s,
            }
            for s in schedules.order_by("pk")
        ],
    }


def settings_message(zone: Zone) -> dict[str, Any]:
    """The settings message for a zone: its version and last computed schedules."""
    return {"version": zone.settings_version, **zone.settings_payload}


def sync_settings() -> list[Zone]:
    """Returns the zones to send settings to, if anything changed.

    A change to any zone gives every zone a new version, which makes the nodes
    forget how long they last had to wait.
    """
    zones = [(zone, settings_payload(zone)) for zone in Zone.objects.all()]
    # A new zone without schedules changes nothing for the others
    changed = any(
        payload != zone.settings_payload
        and (zone.settings_payload is not None or payload["schedules"])
        for zone, payload in zones
    )
    updated = []
    with transaction.atomic():
        for zone, payload in zones:
            if changed or zone.settings_payload is None:
                zone.settings_payload = payload
                zone.settings_version += 1
                zone.save(update_fields=["settings_payload", "settings_version"])
                updated.append(zone)
    return updated


def ack_settings(zone: Zone, version: int) -> None:
    """Record which settings version the node says it has applied."""
    zone.settings_acked = version
    zone.save(update_fields=["settings_acked"])
