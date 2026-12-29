import json
import logging
import os
import time
from typing import Any

import paho.mqtt.client as mqtt
from django.core.management.base import BaseCommand
from django.db import close_old_connections
from paho.mqtt.properties import Properties
from paho.mqtt.reasoncodes import ReasonCode

from irrigation import services
from irrigation.models import Zone

log = logging.getLogger("mqtt_worker")

ROOT = "/"  # set to "" if you drop the leading slash on the ESP32
RETAIN = {"cmd": False, "settings": True}


def send(client: mqtt.Client, device_id: str, kind: str, payload: dict[str, Any]) -> None:
    topic = f"{ROOT}esp32/{device_id}/{kind}"
    client.publish(topic, json.dumps(payload), qos=1, retain=RETAIN[kind])
    log.info("-> %s %s", topic, payload)


def sync_settings(client: mqtt.Client, zone: Zone, force: bool = False) -> None:
    message = services.settings_update(zone, force)
    if message:
        send(client, zone.device_id, "settings", message)


def handle_message(client: mqtt.Client, msg: mqtt.MQTTMessage) -> None:
    parts = msg.topic.strip("/").split("/")

    if len(parts) == 2 and parts[0] == "new":
        sync_settings(client, services.seen(parts[1]), force=True)  # acts as the ACK
        return

    if len(parts) != 3 or parts[0] != "pi":
        return
    _, device_id, kind = parts

    # A retained status is old news: never act on it
    if kind == "state" and msg.retain:
        return

    data = json.loads(msg.payload)
    zone = services.seen(device_id, data.get("battery_v"))

    if kind == "settings":
        version = data.get("version")
        if version is None:
            log.warning("Settings message without version: %s", data)
            return
        services.ack_settings(zone, data["version"])
        return
    if kind != "state":
        return
    status = data["status"]
    if status == "in-progress":
        services.report_in_progress(zone, data.get("run_id"))
    elif status == "sleeping":
        services.report_idle(zone)
    elif status in ("WAIT", "done"):
        if status == "done":
            services.report_done(zone, data.get("run_id"))
        else:
            services.report_idle(zone)
        send(client, device_id, "cmd", services.next_command(zone))


def on_connect(
    client: mqtt.Client,
    userdata: Any,
    flags: mqtt.ConnectFlags,
    reason_code: ReasonCode,
    properties: Properties | None,
) -> None:
    if reason_code.is_failure:
        log.error("Broker refused connection: %s", reason_code)
        return
    log.info("Connected to broker")
    client.subscribe([(f"{ROOT}new/+", 1), (f"{ROOT}pi/+/+", 1)])


def on_message(client: mqtt.Client, userdata: Any, msg: mqtt.MQTTMessage) -> None:
    log.info("<- %s %s", msg.topic, msg.payload)
    close_old_connections()
    try:
        handle_message(client, msg)
    except Exception:  # one bad message must not kill the worker
        log.exception("Could not handle message on %s", msg.topic)


class Command(BaseCommand):
    help = "Bridge between the MQTT broker and the database"

    def handle(self, *args: Any, **options: Any) -> None:
        logging.basicConfig(level=logging.INFO, format="%(asctime)s %(message)s")

        client = mqtt.Client(mqtt.CallbackAPIVersion.VERSION2, client_id="pi-backend", clean_session=False)
        client.username_pw_set(os.environ["MQTT_USERNAME"], os.environ["MQTT_PASSWORD"])
        client.on_connect = on_connect
        client.on_message = on_message
        client.connect_async(
            os.environ.get("MQTT_HOST", "localhost"),
            int(os.environ.get("MQTT_PORT", "1883")),
        )
        client.loop_start()  # network runs on its own thread and reconnects

        try:
            while True:  # housekeeping, including edits made in admin/API
                time.sleep(5)
                close_old_connections()
                try:
                    services.expire_runs()
                    if client.is_connected():
                        for zone in Zone.objects.all():
                            continue
                            # sync_settings(client, zone)
                except Exception as e:
                    log.exception("Housekeeping failed")
                    log.error("Housekeeping failed: %s", e)
        except KeyboardInterrupt:
            pass
        finally:
            client.disconnect()
            client.loop_stop()