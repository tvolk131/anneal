import unittest

from orders_api import app


class OrdersTest(unittest.TestCase):
    def test_create_computes_total(self):
        order = app.create_order(app.NewOrder("c1", [app.LineItem("a", 2, 150), app.LineItem("b", 1, 99)]))
        self.assertEqual(order.total_cents, 399)
        self.assertEqual(app.get_order(order.id), order)

    def test_spec_lists_every_route(self):
        doc = app.spec()
        self.assertEqual(sorted(doc["paths"]), ["/orders", "/orders/{order_id}"])


if __name__ == "__main__":
    unittest.main()
