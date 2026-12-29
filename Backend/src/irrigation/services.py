"""All database reads/writes and decisions. No MQTT in here."""

import math
from datetime import date, datetime, timedelta
from typing import Any

from django.db import transaction
from django.db.models import Q
from django.utils import timezone

from .models import Run, Schedule, Zone

SLEEP_CAP_S = 600  # worst-case delay for "run now"
WAIT_S = 10  # retry delay while another zone waters
MAX_RUN_S = 3600
GRACE = timedelta(minutes=30)  # how late a schedule may still start
PENDING_EXPIRY = timedelta(hours=3)
RUN_MARGIN = timedelta(seconds=60)  # slack before a silent run is "failed"
SENT_HOLD = timedelta(seconds=30)  # time a node has to confirm a run

S = Run.Status


def seen(device_id: str, battery_v: float | None = None) -> Zone:
    zone, _ = Zone.objects.get_or_create(device_id=device_id)
    zone.last_seen = timezone.now()
    fields = ["last_seen"]
    if battery_v is not None:
        zone.battery_v = battery_v
        fields.append("battery_v")
    zone.save(update_fields=fields)
    return zone


def request_run(zone: Zone, duration_s: int) -> Run:
    """'Run now' for the future API. The latest request wins."""
    with transaction.atomic():
        zone.runs.filter(status=S.PENDING).delete()
        return Run.objects.create(zone=zone, duration_s=min(duration_s, MAX_RUN_S))


# ---------- schedule maths ----------
def occurrence(schedule: Schedule, day: date) -> datetime | None:
    if not schedule.days & (1 << day.weekday()):
        return None
    return timezone.make_aware(datetime.combine(day, schedule.start_time))


def queue_due_runs(zone: Zone, now: datetime) -> None:
    today = timezone.localdate(now)
    for s in zone.schedules.filter(enabled=True):
        for day in (today - timedelta(days=1), today):
            start = occurrence(s, day)
            if start is None or not now - GRACE <= start <= now:
                continue
            if start < s.updated_at:  # created or edited after that time
                continue
            if s.last_run_at and s.last_run_at >= start:
                continue
            # A waiting manual run counts as this scheduled one
            if not zone.runs.filter(status=S.PENDING).exists():
                Run.objects.create(zone=zone, duration_s=s.duration_s)
            # .update() leaves updated_at alone
            Schedule.objects.filter(pk=s.pk).update(last_run_at=now)


def seconds_until_next(zone: Zone, now: datetime) -> int:
    today = timezone.localdate(now)
    upcoming = [
        start
        for s in zone.schedules.filter(enabled=True)
        for offset in range(8)
        if (start := occurrence(s, today + timedelta(days=offset))) and start > now
    ]
    if not upcoming:
        return SLEEP_CAP_S
    seconds = math.ceil((min(upcoming) - now).total_seconds())
    return max(5, min(seconds, SLEEP_CAP_S))


# ---------- commands ----------
def next_command(zone: Zone) -> dict[str, str | int]:
    now = timezone.now()
    expire_runs()
    if not zone.enabled:
        return {"cmd": "sleep", "duration_s": SLEEP_CAP_S}

    queue_due_runs(zone, now)
    run = zone.runs.filter(status=S.PENDING).first()
    if run is None:
        return {"cmd": "sleep", "duration_s": seconds_until_next(zone, now)}

    # One zone waters at a time
    busy = Run.objects.exclude(zone=zone).filter(
        Q(status=S.IN_PROGRESS) | Q(status=S.PENDING, sent_at__gte=now - SENT_HOLD)
    )
    if busy.exists():
        return {"cmd": "wait", "duration_s": WAIT_S}

    Run.objects.filter(pk=run.pk).update(sent_at=now)
    return {"cmd": "run", "id": run.pk, "duration_s": min(run.duration_s, MAX_RUN_S)}


def report_in_progress(zone: Zone, run_id: int | None = None) -> None:
    pending = zone.runs.filter(status=S.PENDING)
    if run_id is not None:
        pending = pending.filter(pk=run_id)
    run = pending.first()
    if run is None:
        return
    with transaction.atomic():
        zone.runs.filter(status=S.IN_PROGRESS).update(status=S.FAILED)
        Run.objects.filter(pk=run.pk).update(
            status=S.IN_PROGRESS, started_at=timezone.now()
        )


def report_done(zone: Zone, run_id: int | None = None) -> None:
    if run_id is None:
        runs = zone.runs.filter(status=S.IN_PROGRESS)
    else:
        runs = zone.runs.filter(pk=run_id, status__in=[S.PENDING, S.IN_PROGRESS])
    runs.update(status=S.COMPLETED)


def report_idle(zone: Zone) -> None:
    """Node says waiting/sleeping, so any in-progress run has ended."""
    for run in zone.runs.filter(status=S.IN_PROGRESS):
        elapsed = (timezone.now() - run.started_at).total_seconds()
        run.status = S.COMPLETED if elapsed >= run.duration_s - 2 else S.FAILED
        run.save(update_fields=["status"])


def expire_runs() -> None:
    now = timezone.now()
    Run.objects.filter(status=S.PENDING, created_at__lt=now - PENDING_EXPIRY).update(
        status=S.FAILED
    )
    for run in Run.objects.filter(status=S.IN_PROGRESS, started_at__isnull=False):
        if now > run.started_at + timedelta(seconds=run.duration_s) + RUN_MARGIN:
            Run.objects.filter(pk=run.pk, status=S.IN_PROGRESS).update(status=S.FAILED)


# ---------- settings ----------
def settings_update(zone: Zone, force: bool = False) -> dict[str, Any] | None:
    """Return the settings message if it changed (or force), else None."""
    payload = {
        "max_run_s": MAX_RUN_S,
        "schedules": [
            {
                "start": s.start_time.strftime("%H:%M"),
                "days": s.days,
                "duration_s": s.duration_s,
            }
            for s in zone.schedules.filter(enabled=True).order_by("pk")
        ],
    }
    if payload != zone.settings_payload:
        zone.settings_payload = payload
        zone.settings_version += 1
        zone.save(update_fields=["settings_payload", "settings_version"])
    elif not force:
        return None
    return {"version": zone.settings_version, **payload}


def ack_settings(zone: Zone, version: int) -> None:
    zone.settings_acked = version
    zone.save(update_fields=["settings_acked"])
