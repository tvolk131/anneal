import json
import pathlib
import unittest

import client

SPEC = json.loads(pathlib.Path("spec/openapi.json").read_text(encoding="utf-8"))
SCHEMAS = SPEC["components"]["schemas"]


class ClientContract(unittest.TestCase):
    def test_every_call_exists(self):
        for method, path in client.CALLS:
            with self.subTest(call=f"{method.upper()} {path}"):
                self.assertIn(method, SPEC["paths"].get(path, {}))

    def test_every_field_read_is_required(self):
        for model, fields in client.READS.items():
            for field in fields:
                with self.subTest(field=f"{model}.{field}"):
                    self.assertIn(field, SCHEMAS[model]["properties"])
                    self.assertIn(field, SCHEMAS[model]["required"])

    def test_summarize_sample(self):
        order = {"id": "ord_1", "status": "open", "items": [{"sku": "a", "quantity": 3}], "total_cents": 1250}
        self.assertEqual(client.summarize(order), "ord_1 [open] 3 item(s), 12.50")


if __name__ == "__main__":
    unittest.main()
