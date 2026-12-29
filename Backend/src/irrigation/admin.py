from django.contrib import admin

from .models import Run, Schedule, Zone


@admin.register(Zone)
class ZoneAdmin(admin.ModelAdmin):
    list_display = (
        "__str__",
        "enabled",
        "last_seen",
        "settings_version",
        "settings_acked",
    )


@admin.register(Schedule)
class ScheduleAdmin(admin.ModelAdmin):
    list_display = ("zone", "start_time", "days", "duration_s", "enabled")


@admin.register(Run)
class RunAdmin(admin.ModelAdmin):
    # Adding a Pending run here works as "run now"
    list_display = ("id", "zone", "status", "duration_s", "created_at", "started_at")
