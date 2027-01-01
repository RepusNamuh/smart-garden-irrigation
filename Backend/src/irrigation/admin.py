from django import forms
from django.contrib import admin
from django.utils import timezone

from . import services
from .models import Run, Schedule, Zone


@admin.register(Zone)
class ZoneAdmin(admin.ModelAdmin):
    """Zones, with the actions a user has until there is a front end."""
    list_display = (
        "__str__",
        "enabled",
        "setup_done",
        "last_seen",
        "settings_version",
        "settings_acked",
        "next_scheduled",
        "cancel_start",
    )
    actions = ("finish_setup", "stop_watering", "cancel_next_run")

    @admin.display(description="Next scheduled")
    def next_scheduled(self, zone):
        """Column: the start which the cancel action would skip."""
        start = services.cancel_target(zone, timezone.now())
        return timezone.localtime(start) if start else None

    @admin.action(description="Finish setup")
    def finish_setup(self, request, queryset):
        """Action: let new nodes leave first boot setup."""
        for zone in queryset:
            services.finish_setup(zone)
            self.message_user(request, f"{zone}: the node is told at its next check-in")

    @admin.action(description="Stop watering")
    def stop_watering(self, request, queryset):
        """Action: stop the selected zones at their next check-in."""
        for zone in queryset:
            if services.request_stop(zone):
                self.message_user(request, f"{zone}: will stop at its next check-in (about 5 min)")
            else:
                self.message_user(request, f"{zone}: nothing is watering")

    @admin.action(description="Cancel next scheduled run")
    def cancel_next_run(self, request, queryset):
        """Action: skip the next scheduled run of the selected zones."""
        for zone in queryset:
            start = services.request_cancel(zone)
            when = f"{timezone.localtime(start):%a %H:%M}" if start else "nothing"
            self.message_user(request, f"{zone}: cancelling {when}")


@admin.register(Schedule)
class ScheduleAdmin(admin.ModelAdmin):
    list_display = ("zone", "start_time", "days", "duration_s", "enabled")


class RunForm(forms.ModelForm):
    """The run form in the admin. Adding a run there is "run now"."""
    class Meta:
        model = Run
        fields = "__all__"

    def clean(self):
        """Refuse a new run while anything is watering."""
        data = super().clean()
        # Adding a Pending run is "run now", which is refused while anything waters
        if self.instance.pk is None and data.get("status") == Run.Status.PENDING:
            busy = services.running_run()
            if busy:
                raise forms.ValidationError(services.busy_message(busy))
        return data


@admin.register(Run)
class RunAdmin(admin.ModelAdmin):
    # Adding a Pending run here works as "run now"
    form = RunForm
    list_display = (
        "id", "zone", "kind", "status", "duration_s", "due_at", "created_at", "started_at"
    )
