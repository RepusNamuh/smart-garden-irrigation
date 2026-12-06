import uuid
from django.db import models

class Zone(models.Model):
	name = models.CharField(max_length=100)
	node_id = models.IntegerField(max_length=50, unique=True)
	serial_number = models.CharField(max_length=100, unique=True)
	ip_addr = models.GenericIPAddressField(protocol='IPv4', null=True, unique=True)
	enabled = models.BooleanField(default=True)
	config_version = models.PositiveIntegerField(default=1)
	applied_version = models.PositiveIntegerField(default=0)
	mode = models.CharField(choices=[("time", "Time"), ("Volume", "volume")], max_length=10, default="volume")
	target_minutes = models.PositiveIntegerField(null=True)
	target_volume = models.PositiveIntegerField(null=True)
	max_watering_time = models.PositiveIntegerField(default=30)
	min_pressure = models.PositiveIntegerField(null=True)
	min_flow = models.PositiveIntegerField(null=True)
	last_seen = models.DateTimeField(null=True)
	battery_v = models.FloatField(null=True)

class WakeTime(models.Model):
	zone = models.ForeignKey(Zone, on_delete=models.CASCADE)
	time_of_day = models.TimeField()
	days = models.CharField(max_length=7)
	order = models.PositiveIntegerField(default=0)
	enabled = models.BooleanField(default=True)

	class Meta:
		constraints = [models.UniqueConstraint(fields=['zone', 'time_of_day', 'days'], name='one_wake_per_zone_per_time')]

class Event(models.Model):                  # one occurrence, e.g. "the 6:00 event on 7 Dec"
    scheduled_for = models.DateTimeField()              # planned start (06:00)
    started_at    = models.DateTimeField(null=True)     # when watering really began
    finished_at   = models.DateTimeField(null=True)
    status        = models.CharField(max_length=12)     # waiting / checking_in / running / done / partial
    trigger       = models.CharField(max_length=10)     # "schedule" or "manual"

class Run(models.Model):                    # one zone's part of an event
    event    = models.ForeignKey(Event, on_delete=models.CASCADE, related_name="runs")
    zone     = models.ForeignKey(Zone, on_delete=models.CASCADE)
    run_id   = models.UUIDField(default=uuid.uuid4, unique=True)  # sent to the node
    status   = models.CharField(max_length=12)   # pending / running / done / failed / missed / unconfirmed
    started_at  = models.DateTimeField(null=True)
    finished_at = models.DateTimeField(null=True)
    litres   = models.FloatField(null=True)      # actual volume the node reports
