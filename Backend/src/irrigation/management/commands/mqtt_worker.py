import json
import logging
import os
import threading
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
# The database is used from both the network thread and the housekeeping loop
LOCK = threading.Lock()


def send(client: mqtt.Client, device_id: str, kind: str, payload: Any) -> None:
    """Publish one message to a node."""
    # Never retained: settings are re-sent on every /new, commands are only for now
    topic = f"{ROOT}esp32/{device_id}/{kind}"
    client.publish(topic, json.dumps(payload), qos=1, retain=False)
    log.info("-> %s %s", topic, payload)


def send_settings(client: mqtt.Client, zone: Zone) -> None:
    """Send a node its schedules."""
    send(client, zone.device_id, "settings", services.settings_message(zone))


def handle_message(client: mqtt.Client, msg: mqtt.MQTTMessage) -> None:
    """Pass a message from a node to services, and send back what it should do next."""
    parts = msg.topic.strip("/").split("/")
    # Anything retained is old news: never act on it
    if msg.retain:
        return

    if len(parts) == 2 and parts[0] == "new":
        # Also sent on a reconnect mid-run, so only settings belong here
        zone = services.seen(parts[1])
        updated = services.sync_settings()
        for other in updated:
            send_settings(client, other)
        if zone not in updated:
            zone.refresh_from_db()
            send_settings(client, zone)
        return

    if len(parts) != 3 or parts[0] != "pi":
        return
    _, device_id, kind = parts
    data = json.loads(msg.payload)
    zone = services.seen(device_id)

    if kind == "settings":
        version = data.get("version")
        if version is None:
            log.warning("Settings message without version: %s", data)
            return
        services.ack_settings(zone, version)
        return
    if kind != "status":
        return

    # The node sleeps soon after going quiet, so answer now
    commands = []
    if data == "done":
        services.report_done(zone)
    elif "in-progress" in data:
        services.report_in_progress(zone, data["in-progress"])
        commands = services.held_commands(zone)
    elif "watering" in data:
        commands = services.report_watering(zone, data["watering"])
    elif "wait" in data:
        services.report_idle(zone)
        if data["wait"] == "setup":
            commands = services.reply_in_setup(zone)
        else:
            scheduled = data["wait"] in ("scheduled run", "wake for scheduled run")
            commands = services.reply(zone, scheduled)
    for command in commands:
        send(client, device_id, "cmd", command)


def on_connect(
    client: mqtt.Client,
    userdata: Any,
    flags: mqtt.ConnectFlags,
    reason_code: ReasonCode,
    properties: Properties | None,
) -> None:
    """Subscribe to the nodes' topics, again after every reconnect."""
    if reason_code.is_failure:
        log.error("Broker refused connection: %s", reason_code)
        return
    log.info("Connected to broker")
    client.subscribe([(f"{ROOT}new/+", 1), (f"{ROOT}pi/+/+", 1)])


def on_message(client: mqtt.Client, userdata: Any, msg: mqtt.MQTTMessage) -> None:
    """paho's callback: handle one message, logging errors rather than raising them."""
    log.info("<- %s %s", msg.topic, msg.payload)
    try:
        with LOCK:
            close_old_connections()
            handle_message(client, msg)
    except Exception:  # one bad message must not kill the worker
        log.exception("Could not handle message on %s", msg.topic)


def housekeeping(client: mqtt.Client) -> None:
    """The periodic work: give up on dead runs and send changed settings.

    This is how edits made in the admin reach the nodes.
    """
    services.expire_runs()
    if not client.is_connected():
        return
    for zone in services.sync_settings():
        send_settings(client, zone)


class Command(BaseCommand):
    help = "Bridge between the MQTT broker and the database"

    def handle(self, *args: Any, **options: Any) -> None:
        """Connect to the broker and bridge messages until interrupted."""
        logging.basicConfig(level=logging.INFO, format="%(asctime)s %(message)s")

        client = mqtt.Client(mqtt.CallbackAPIVersion.VERSION2, client_id="pi-backend", clean_session=True)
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
                try:
                    with LOCK:
                        close_old_connections()
                        housekeeping(client)
                except Exception:
                    log.exception("Housekeeping failed")
        except KeyboardInterrupt:
            pass
        finally:
            client.disconnect()
            client.loop_stop()