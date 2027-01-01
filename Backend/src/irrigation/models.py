from django.core.validators import MaxValueValidator, MinValueValidator
from django.db import models
from django.db.models import Q


class Zone(models.Model):
    """One node and the plants it waters, created the first time the node speaks."""
    device_id = models.CharField(max_length=64, unique=True)
    name = models.CharField(max_length=100, blank=True)
    drippers = models.PositiveIntegerField(default=0)
    enabled = models.BooleanField(default=True)
    last_seen = models.DateTimeField(null=True, blank=True)
    battery_v = models.FloatField(null=True, blank=True)
    # Managed by the MQTT worker
    settings_payload = models.JSONField(null=True, blank=True, editable=False)
    settings_version = models.PositiveIntegerField(default=0, editable=False)
    settings_acked = models.PositiveIntegerField(default=0, editable=False)
    # Requests waiting for the MQTT worker to deliver them
    # The node stays awake after its first boot until it is told this
    setup_done = models.BooleanField(default=False, editable=False)
    stop_run = models.PositiveBigIntegerField(null=True, blank=True, editable=False)
    cancel_start = models.DateTimeField(null=True, blank=True, editable=False)

    def __str__(self):
        """The zone's name if it has one, otherwise the node's ID."""
        return self.name or self.device_id


class Schedule(models.Model):
    """A weekly watering time for a zone. The node has a copy and decides when it is due."""
    zone = models.ForeignKey(Zone, on_delete=models.CASCADE, related_name="schedules")
    start_time = models.TimeField()
    # Bitmask: Mon=1, Tue=2, Wed=4, Thu=8, Fri=16, Sat=32, Sun=64
    days = models.PositiveSmallIntegerField(
        default=127, validators=[MinValueValidator(1), MaxValueValidator(127)]
    )
    duration_s = models.PositiveIntegerField()
    enabled = models.BooleanField(default=True)
    updated_at = models.DateTimeField(auto_now=True)
    last_run_at = models.DateTimeField(null=True, blank=True, editable=False)


class Run(models.Model):
    """One watering, from being asked for or falling due to how it ended."""
    class Status(models.IntegerChoices):
        PENDING = 0
        IN_PROGRESS = 1
        COMPLETED = 2
        FAILED = 3
        SKIPPED = 4  # cancelled, or the node refused to water
        STOPPED = 5  # ended early

    class Kind(models.IntegerChoices):
        SCHEDULED = 0
        ON_DEMAND = 1

    zone = models.ForeignKey(Zone, on_delete=models.CASCADE, related_name="runs")
    duration_s = models.PositiveIntegerField()
    kind = models.SmallIntegerField(choices=Kind.choices, default=Kind.ON_DEMAND)
    # The set start time of the schedule this run is for
    due_at = models.DateTimeField(null=True, blank=True, editable=False)
    # The node was told to wait and should ask again then
    retry_at = models.DateTimeField(null=True, blank=True, editable=False)
    status = models.SmallIntegerField(choices=Status.choices, default=Status.PENDING)
    created_at = models.DateTimeField(auto_now_add=True)
    sent_at = models.DateTimeField(null=True, blank=True)
    started_at = models.DateTimeField(null=True, blank=True)

    class Meta:
        constraints = [
            models.UniqueConstraint(
                fields=["zone", "kind", "status"],
                condition=Q(status__in=[0, 1]),
                name="one_active_run_per_kind",
            )
        ]
