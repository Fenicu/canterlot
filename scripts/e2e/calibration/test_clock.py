"""Проверки часов на копиях событий, не замер стоимости выпуска."""

import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

from observer import accept, bounds, difference


class ClockTest(unittest.TestCase):
    def test_intermission_is_not_part_of_either_half(self):
        for order in ('AB', 'BA'):
            halves = dict(zip(order, [(10, 90, 110), (10000, 10080, 10100)]))
            self.assertEqual(difference(halves), (0, 0))

    def test_repeat_and_lost_final_response(self):
        events = [('accepted', 10), ('accepted', 900), ('activate', 901),
                  ('activate', 950), ('confirmed', 961)]
        self.assertEqual(bounds(events), (10, 901, 961))
        self.assertEqual(bounds(events[:-1]), (10, 901, None))
        self.assertEqual(difference({'A': bounds(events), 'B': (0, 1, 51)}), (900, 10))
        with self.assertRaises(ValueError):
            difference({'A': bounds(events[:-1]), 'B': (0, 1, 51)})

    def test_reopen_only_accepts_identical_input(self):
        with TemporaryDirectory() as root:
            path = Path(root) / 'receipt.db'
            raw = b'test_seams=dispatch\nfirst'
            with self.assertRaises(ValueError):
                accept(path, 'A', b'unmarked')
            first = accept(path, 'A', raw)
            self.assertEqual(accept(path, 'A', raw), first)
            for name, data in [('A', raw + b'other'), ('B', raw)]:
                with self.assertRaises(ValueError):
                    accept(path, name, data)
            self.assertEqual(accept(path, 'A', raw), first)


if __name__ == '__main__':
    unittest.main()
