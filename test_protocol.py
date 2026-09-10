import unittest
import struct
from unittest.mock import MagicMock
from mx_dpi import (
    HIDPPDevice,
    REPORT_LONG,
    REPORT_SHORT,
    FEATURE_ROOT,
    FEATURE_DEVICE_NAME,
    FEATURE_ADJUSTABLE_DPI,
    FEATURE_UNIFIED_BATTERY,
    FEATURE_REPROG_CONTROLS_V4,
    CID_TOP_BUTTON,
)

class MockHIDHandle:
    def __init__(self):
        self.written_reports = []
        self.responses = []

    def write(self, data):
        self.written_reports.append(bytes(data))
        return len(data)

    def send_feature_report(self, data):
        self.written_reports.append(bytes(data))
        return len(data)

    def read(self, max_length, timeout_ms=50):
        if self.responses:
            return self.responses.pop(0)
        return []

class TestHIDPPProtocol(unittest.TestCase):
    def setUp(self):
        self.mock_handle = MockHIDHandle()
        self.device = HIDPPDevice(self.mock_handle, b"test_path", 0x01, "Unifying Receiver")

    def test_get_feature_index(self):
        # When querying root feature 0x0000 for FEATURE_ADJUSTABLE_DPI (0x2201)
        # Device replies with feature index 0x07
        def simulate_response(written):
            req = self.mock_handle.written_reports[-1]
            sw_id = req[3] & 0x0F
            # Response: [0x11, dev_idx=0x01, feat_idx=0x00, (fn=0 | sw_id), feat_index=0x07, feat_type=0x00, ver=0x00, ...]
            resp = bytearray(20)
            resp[0] = REPORT_LONG
            resp[1] = 0x01  # dev_idx
            resp[2] = 0x00  # feature 0x00
            resp[3] = sw_id
            resp[4] = 0x07  # assigned feature index
            self.mock_handle.responses.append(list(resp))

        # Hook mock handle to enqueue response upon write
        orig_write = self.mock_handle.write
        def write_and_respond(data):
            res = orig_write(data)
            simulate_response(data)
            return res
        self.mock_handle.write = write_and_respond

        idx = self.device.get_feature_index(FEATURE_ADJUSTABLE_DPI)
        self.assertEqual(idx, 0x07)
        # Should be cached
        self.assertEqual(self.device.feature_cache[FEATURE_ADJUSTABLE_DPI], 0x07)

    def test_get_dpi(self):
        self.device.feature_cache[FEATURE_ADJUSTABLE_DPI] = 0x07

        def write_and_respond(data):
            orig_write = self.mock_handle.write
            res = len(data)
            self.mock_handle.written_reports.append(bytes(data))
            sw_id = data[3] & 0x0F
            # Response for getSensorDpi:
            # [0x11, 0x01, 0x07, (2<<4)|sw_id, sensor=0x00, curr_dpi=1600 (0x0640), def_dpi=1000 (0x03E8), ...]
            resp = bytearray(20)
            resp[0] = REPORT_LONG
            resp[1] = 0x01
            resp[2] = 0x07
            resp[3] = (0x02 << 4) | sw_id
            resp[4] = 0x00
            resp[5:7] = struct.pack(">H", 1600)
            resp[7:9] = struct.pack(">H", 1000)
            self.mock_handle.responses.append(list(resp))
            return res

        self.mock_handle.write = write_and_respond

        dpi_info = self.device.get_dpi()
        self.assertIsNotNone(dpi_info)
        curr, default = dpi_info
        self.assertEqual(curr, 1600)
        self.assertEqual(default, 1000)

    def test_set_dpi(self):
        self.device.feature_cache[FEATURE_ADJUSTABLE_DPI] = 0x07

        def write_and_respond(data):
            self.mock_handle.written_reports.append(bytes(data))
            sw_id = data[3] & 0x0F
            # Echo response for setSensorDpi:
            resp = bytearray(20)
            resp[0] = REPORT_LONG
            resp[1] = 0x01
            resp[2] = 0x07
            resp[3] = (0x03 << 4) | sw_id
            resp[4] = 0x00
            resp[5:7] = struct.pack(">H", 1800)
            self.mock_handle.responses.append(list(resp))
            return len(data)

        self.mock_handle.write = write_and_respond

        success = self.device.set_dpi(1800)
        self.assertTrue(success)
        # Verify the outgoing packet structure
        last_req = self.mock_handle.written_reports[-1]
        self.assertEqual(last_req[0], REPORT_LONG)
        self.assertEqual(last_req[1], 0x01)
        self.assertEqual(last_req[2], 0x07)
        self.assertEqual(last_req[3] >> 4, 0x03) # function 3
        self.assertEqual(last_req[4], 0x00) # sensor 0
        target_dpi = struct.unpack(">H", last_req[5:7])[0]
        self.assertEqual(target_dpi, 1800)

    def test_set_button_divert(self):
        self.device.feature_cache[FEATURE_REPROG_CONTROLS_V4] = 0x0A

        def write_and_respond(data):
            self.mock_handle.written_reports.append(bytes(data))
            sw_id = data[3] & 0x0F
            resp = bytearray(20)
            resp[0] = REPORT_LONG
            resp[1] = 0x01
            resp[2] = 0x0A
            resp[3] = (0x03 << 4) | sw_id
            resp[4:6] = struct.pack(">H", CID_TOP_BUTTON)
            resp[6] = 0x01
            self.mock_handle.responses.append(list(resp))
            return len(data)

        self.mock_handle.write = write_and_respond

        success = self.device.set_button_divert(CID_TOP_BUTTON, True)
        self.assertTrue(success)

        last_req = self.mock_handle.written_reports[-1]
        self.assertEqual(last_req[0], REPORT_LONG)
        self.assertEqual(last_req[1], 0x01)
        self.assertEqual(last_req[2], 0x0A)
        self.assertEqual(last_req[3] >> 4, 0x03)
        self.assertEqual(struct.unpack(">H", last_req[4:6])[0], CID_TOP_BUTTON)
        self.assertEqual(last_req[6], 0x01)

    def test_cycle_dpi_presets(self):
        self.device.feature_cache[FEATURE_ADJUSTABLE_DPI] = 0x07

        current_mock_dpi = 1000

        def write_and_respond(data):
            nonlocal current_mock_dpi
            self.mock_handle.written_reports.append(bytes(data))
            sw_id = data[3] & 0x0F
            fn = data[3] >> 4
            resp = bytearray(20)
            resp[0] = REPORT_LONG
            resp[1] = 0x01
            resp[2] = 0x07
            resp[3] = (fn << 4) | sw_id

            if fn == 0x02:  # getSensorDpi
                resp[4] = 0x00
                resp[5:7] = struct.pack(">H", current_mock_dpi)
                resp[7:9] = struct.pack(">H", 1000)
            elif fn == 0x03:  # setSensorDpi
                current_mock_dpi = struct.unpack(">H", data[5:7])[0]
                resp[4] = 0x00
                resp[5:7] = struct.pack(">H", current_mock_dpi)

            self.mock_handle.responses.append(list(resp))
            return len(data)

        self.mock_handle.write = write_and_respond

        presets = [1000, 1400, 1800, 2400]
        # From 1000 -> next should be 1400
        new_dpi = self.device.cycle_dpi_presets(presets)
        self.assertEqual(new_dpi, 1400)

        # From 1400 -> next should be 1800
        new_dpi = self.device.cycle_dpi_presets(presets)
        self.assertEqual(new_dpi, 1800)

        # From 1800 -> next should be 2400
        new_dpi = self.device.cycle_dpi_presets(presets)
        self.assertEqual(new_dpi, 2400)

        # From 2400 -> wraps around to 1000
        new_dpi = self.device.cycle_dpi_presets(presets)
        self.assertEqual(new_dpi, 1000)

if __name__ == "__main__":
    unittest.main()

