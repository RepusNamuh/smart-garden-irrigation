import storage_model as storage_model
import asyncio
from bleak import BleakScanner, BleakClient
# Goal for the backend
# 1. To manage ESP32 devices, that is to monitor their status, configure them, 
# and wirelessly update their firmware.
# 2. To manage watering schedules, that is to create, update, and delete watering schedules
# on command from the frontend, and to send relay it to the correct ESP32 device.

"""
How to first connect to an ESP32 device:
1.1 First, flash the ESP32 device with the written firmware.
1.2.1 Then, use the backend to discover new Bluetooth devices in the vicinity.
1.2.2 Then, use the backend to connect to the desire ESP32 device.
1.3.1 Or, in the initial setup, the ESP32 device can be configured to automatically search for the 
network and connect to it.
1.3.2 Then, the backend can be used to search for device on the network and connect to it.

Notes: With regard to first connection, to connect via network, PI needs to be aware of the IP addr of the ESP32.
But that is not possible on first connection, so the only way is to communicate first via Bluetooth.
"""
def discover_new_bluetooth_devices():
	"""
	Discover new Bluetooth devices in the vicinity."""
	pass

def connect_to_bluetooth_device(device):
	"""
	Connect to a specific Bluetooth device."""
	pass

def esp32_first_setup():
	"""
	Perform the initial setup for the ESP32 device"""
	pass