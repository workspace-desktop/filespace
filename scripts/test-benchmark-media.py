#!/usr/bin/env python3
import importlib.util
from pathlib import Path
import tempfile
import unittest
spec = importlib.util.spec_from_file_location('bench', Path(__file__).with_name('benchmark-media.py'))
bench = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bench)

class Metrics(unittest.TestCase):
    def test_release_and_retention_growth(self):
        points = [(0,100), (2,200), (4,140), (6,210), (8,150)]
        samples = [{'time': t, 'tree': {'pss_mib': value}, 'cpu': {'7':t/2}, 'processes':1} for t,value in points]
        marks = {name:{'time':t} for name,t in [('baseline',0),('cycle-1-left',2),('cycle-1-recovery-5s',4),('cycle-2-left',6),('cycle-2-recovery-5s',8)]}
        result = bench.summarize(samples,marks,2,[5])
        self.assertEqual(result['cycles'][0]['released_peak_growth_percent'],60)
        self.assertEqual(result['retention_growth_first_to_last_mib'],10)
        self.assertEqual(result['sampled_cpu_seconds_lower_bound'],4)
    def test_workload_preserves_filename_commas(self):
        with tempfile.TemporaryDirectory() as root:
            root=Path(root)
            commands,phases=bench.workload(root,['Song, Part 2.mp3'],root/'empty',root,2,1200,[5,15,30])
            self.assertIn('select:Song, Part 2.mp3',commands)
            self.assertEqual(commands.count('ToggleInspector'),4)
            self.assertEqual(len({p['name'] for p in phases}),len(phases))
            self.assertEqual(phases[-1]['location'],str(root/'empty'))
    def test_paired_summary_weights_trials_not_individual_cycles(self):
        import json
        spec = importlib.util.spec_from_file_location('summary', Path(__file__).with_name('summarize-media-builds.py'))
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            results = []
            for peaks, recovery in [([100, 200], 50), ([300, 400], 100)]:
                results.append({'case':'music','edition':'egui','variant':'before','summary':{
                    'cycles':[{'baseline_pss_mib':20,'peak_pss_mib':peak,'recovered_pss_mib':recovery} for peak in peaks],
                    'retention_growth_first_to_last_mib':0,'sampled_cpu_seconds_lower_bound':2}})
            (root/'results.json').write_text(json.dumps(results))
            (root/'manifest.json').write_text(json.dumps({'settings':{},'trials':2}))
            row = module.summarize(root)['rows'][0]
            self.assertEqual(row['median']['peak_pss_mib'], 300)
            self.assertEqual(row['median']['final_recovery_pss_mib'], 75)
            self.assertEqual(row['trials'], 2)
    def test_sampler_includes_main_process(self):
        row=bench.sample(__import__('os').getpid())
        self.assertGreater(row['main']['pss_mib'],0)
        self.assertGreaterEqual(row['tree']['pss_mib'],row['main']['pss_mib'])

if __name__=='__main__': unittest.main()
