#!/usr/bin/env python3
"""Summarize the serial --latency fixture's fixed-label timing records (milliseconds)."""
import argparse
from collections import defaultdict
import json
from pathlib import Path
import re
import statistics


def summarize(path):
    runs, current = [], None
    selections = defaultdict(int)
    for line in path.read_text().splitlines():
        action = re.search(r'benchmark latency sample=(\d+) action=(\w+)', line)
        if action:
            sample, kind = int(action[1]), action[2]
            if kind == 'select_original':
                # The fixture alternates the adjacent plain message and newsletter.
                kind = 'select_plain' if selections[sample] % 2 == 0 else 'select_newsletter'
                selections[sample] += 1
            current = dict(sample=sample, action=kind, stages_ms={})
        timing = re.search(r'stage=(\w+) duration_us=(\d+)', line)
        if not timing or current is None:
            continue
        stage, milliseconds = timing[1], int(timing[2]) / 1000
        stages = current['stages_ms']
        # A cancelled previous document can finish a frame while the next
        # selection initializes. Its frame is not part of the new first paint.
        if current['action'] != 'reply' and 'reader_initialize_roundtrip' not in stages:
            if stage.startswith(('reader_frame_', 'reader_tile_')) or stage in (
                'display_layout', 'rasterize', 'pack_rgb'
            ):
                continue
        # Only the first tile is user-visible latency. The Clean pipeline parses
        # twice: retain both parse durations rather than including prefetch paints.
        if stage in ('html_parse_images_fonts',):
            stages[stage] = stages.get(stage, 0) + milliseconds
        else:
            stages.setdefault(stage, milliseconds)
        if stage in ('reader_selection_to_present_return', 'reply_to_present_return',
                     'reader_selection_to_redraw_dispatch', 'reply_to_redraw_dispatch'):
            runs.append(current)
            current = None
    summary = {}
    for kind in sorted({r['action'] for r in runs}):
        selected = [r for r in runs if r['action'] == kind]
        stages = {}
        for stage in sorted({s for r in selected for s in r['stages_ms']}):
            values = sorted(r['stages_ms'][stage] for r in selected if stage in r['stages_ms'])
            stages[stage] = dict(n=len(values), median=statistics.median(values), minimum=values[0], maximum=values[-1])
        summary[kind] = stages
    endpoints = sorted({s for r in runs for s in r['stages_ms'] if s.endswith(('_to_present_return', '_to_redraw_dispatch'))})
    return dict(log=str(path.resolve()), endpoints=endpoints, samples=runs, summary_ms=summary)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('log', type=Path)
    args = parser.parse_args()
    print(json.dumps(summarize(args.log), indent=2))
