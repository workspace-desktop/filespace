#!/usr/bin/env python3
"""Summarize paired benchmark runs without conflating warm caches with leaks."""
import argparse
import json
import statistics
from pathlib import Path


def summarize(root):
    results=json.loads((root/'results.json').read_text())
    manifest=json.loads((root/'manifest.json').read_text())
    rows=[]
    for case in sorted({r['case'] for r in results}):
        for edition in ('egui','gpui'):
            for variant in ('before','after'):
                group=[r for r in results if (r['case'],r['edition'],r['variant'])==(case,edition,variant)]
                if not group: continue
                # Each trial contributes one peak and one final recovery value.
                values={
                    'baseline_pss_mib':[r['summary']['cycles'][0]['baseline_pss_mib'] for r in group],
                    'peak_pss_mib':[max(c['peak_pss_mib'] for c in r['summary']['cycles']) for r in group],
                    'final_recovery_pss_mib':[r['summary']['cycles'][-1]['recovered_pss_mib'] for r in group],
                    'cycle_retention_growth_mib':[r['summary']['retention_growth_first_to_last_mib'] for r in group],
                    'sampled_cpu_seconds_lower_bound':[r['summary']['sampled_cpu_seconds_lower_bound'] for r in group],
                }
                rows.append({'case':case,'edition':edition,'variant':variant,'trials':len(group),
                             'median':{k:statistics.median(v) for k,v in values.items()},
                             'range':{k:[min(v),max(v)] for k,v in values.items()}})
    return {'raw_results':str(root), 'settings':manifest['settings'], 'trials_planned':manifest['trials'],
            'scope':'Process-tree PSS in MiB; final recovery follows the last browsing cycle. CPU is sampled cumulative seconds, not a scrolling FPS score.', 'rows':rows}


if __name__=='__main__':
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('root',type=Path)
    parser.add_argument('--output',type=Path)
    args=parser.parse_args()
    text=json.dumps(summarize(args.root),indent=2)+'\n'
    if args.output: args.output.write_text(text)
    else: print(text)
