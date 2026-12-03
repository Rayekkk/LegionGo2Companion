# SPDX-License-Identifier: BSD-3-Clause
import copy
import pathlib
import tempfile
import unittest
from fan_policy import *


class FanPolicyTests(unittest.TestCase):
    def test_templates_are_valid_ordered_starting_points_and_defaults_are_independent(self):
        self.assertEqual(set(TEMPLATES),{'silent','balanced','aggressive'})
        for curve in TEMPLATES.values():self.assertEqual(validate_curve(curve),curve)
        self.assertEqual(defaults()['global_curve'],TEMPLATES['balanced'])
        self.assertEqual(defaults()['display_unit'],'rpm');self.assertFalse(defaults()['assign_tdp_presets'])
        self.assertFalse(defaults()['enabled']);self.assertEqual(defaults()['presets'],{})
        original=copy.deepcopy(TEMPLATES)
        modified=defaults();modified['global_curve'][0][1]=MAX_RPM
        self.assertEqual(TEMPLATES,original)
        for temp in range(101):
            self.assertLessEqual(target_for(TEMPLATES['silent'],temp),target_for(TEMPLATES['balanced'],temp))
            self.assertLessEqual(target_for(TEMPLATES['balanced'],temp),target_for(TEMPLATES['aggressive'],temp))

    def test_only_schema_4_loads_and_dev_archive_keys_are_dropped(self):
        # Fan first shipped (2.1.0) at schema 4; older or unknown schemas fail closed.
        for schema in (1, 2, 3, 5, True, 4.0, '4', None):
            with self.subTest(schema=schema), self.assertRaises(ValueError):
                validate_settings(dict(defaults(), schema=schema))
        current=dict(defaults(),enabled=True,revision=7,display_unit='percent',presets={'custom':TEMPLATES['silent']})
        # The owner's dev console still has these two keys inside a schema-4 file.
        dev=dict(current,**dict(curve_archive_v2={'global':TEMPLATES['silent'],'presets':{}},
             legacy_curves={'global':[[t,1500] for t in range(50,101,5)][:10],'presets':{}}))
        self.assertEqual(validate_settings(dev),current)
        for bad in (None,1,'false',[],{}):
            with self.assertRaises(ValueError):validate_settings(dict(current,assign_tdp_presets=bad))

    def test_eight_points_final_at_100_never_stops_one_degree_and_real_stop(self):
        self.assertEqual(validate_curve(DEFAULT_CURVE), DEFAULT_CURVE)
        for curve in [DEFAULT_CURVE[:-1], DEFAULT_CURVE+[DEFAULT_CURVE[-1]],
                      [[50, 0]]*8, [[50, 1499]]*8, [[50, True]]*8]:
            with self.subTest(curve=curve), self.assertRaises(ValueError):
                validate_curve(curve)
        self.assertEqual(validate_curve([[t,0 if i<7 else MAX_RPM] for i,(t,_) in enumerate(DEFAULT_CURVE)])[0][1],0)
        for index, axis, value in [(0,0,-1),(7,0,99),(5,0,DEFAULT_CURVE[4][0]),(7,1,0),(7,1,1),
                                  (7,1,MIN_RPM-1),(7,1,MAX_RPM+1),(7,1,5300),(7,1,DEFAULT_CURVE[6][1]-1),(2,0,True),(2,1,float('nan')),(0,1,1400)]:
            bad = copy.deepcopy(DEFAULT_CURVE); bad[index][axis] = value
            with self.subTest(index=index, value=value), self.assertRaises(ValueError):
                validate_curve(bad)

    def test_final_point_speed_is_editable_but_100c_still_forces_full_speed(self):
        for rpm in (LAST_MIN_RPM, LAST_MIN_RPM+1, 3000, MAX_RPM-1, MAX_RPM):
            curve=[[t,0 if i<7 else rpm] for i,(t,_) in enumerate(DEFAULT_CURVE)]
            self.assertEqual(validate_curve(curve)[7],[100,rpm])
        for rpm in (0, MIN_RPM, LAST_MIN_RPM-1):
            with self.assertRaises(ValueError):validate_curve([[t,0 if i<7 else rpm] for i,(t,_) in enumerate(DEFAULT_CURVE)])
        low=[[t,MIN_RPM] for t,_ in DEFAULT_CURVE[:7]]+[[100,LAST_MIN_RPM]]
        self.assertEqual(validate_curve(low),low)
        self.assertLessEqual(target_for(low,99.9),LAST_MIN_RPM)
        for temp in (100,100.5,120):self.assertEqual(target_for(low,temp),MAX_RPM)
        p=CurveControl(0,99,low)
        for tick in range(1,41):self.assertLessEqual(p.step(low,99,tick/4),LAST_MIN_RPM)
        self.assertEqual(p.step(low,100,10.25),MAX_RPM,'hard maximum bypasses a 2000 RPM final point')
        self.assertEqual(CurveControl(0,100,low).target,MAX_RPM)

    def test_interpolation_never_requests_firmware_deadband(self):
        stop_ramp=[[t,0 if i<2 else MIN_RPM] for i,(t,_) in enumerate(DEFAULT_CURVE)]
        for c in [DEFAULT_CURVE, stop_ramp, [[t,MIN_RPM] for t,_ in DEFAULT_CURVE], [[t,MAX_RPM] for t,_ in DEFAULT_CURVE]]:
            targets = [target_for(c, t/10) for t in range(-100, 1501)]
            self.assertTrue(all(valid_rpm(r) for r in targets))
            self.assertEqual(targets, sorted(targets))
        for temp in [True, float('inf'), float('nan'), None, '55']:
            with self.assertRaises(ValueError): target_for(DEFAULT_CURVE, temp)

    def test_start_is_direct_rise_is_fast_and_thermal_descent_is_damped(self):
        c = [[t,MIN_RPM] for t,_ in DEFAULT_CURVE]
        p = CurveControl(0,50,c)
        values = [p.step(c,50,i/4) for i in range(120)]
        self.assertEqual(set(values),{MIN_RPM})
        high = [[t,MAX_RPM] for t,_ in DEFAULT_CURVE]
        self.assertEqual(p.step(high,80,30),3500)
        self.assertEqual(p.step(high,80,30.25),MAX_RPM)
        self.assertEqual(p.step(c,79,31),MAX_RPM)  # hysteresis
        self.assertEqual(p.step(c,77,32),MAX_RPM)
        self.assertEqual(p.step(c,77,36),MAX_RPM)  # dwell
        self.assertEqual(p.step(c,77,37),MAX_RPM-300)
        self.assertEqual(p.step(c,77,38),MAX_RPM-300)  # step-down interval
        self.assertEqual(p.step(c,77,39),MAX_RPM-600)

    def test_settings_schema_assignments_and_defaults_are_isolated(self):
        a, b = defaults(), defaults(); original=copy.deepcopy(b)
        a['global_curve'][0][1]=MAX_RPM
        self.assertEqual(b,original)
        self.assertFalse(validate_settings(b)['enabled'])
        for value in [dict(b,schema=99),dict(b,enabled='false'),dict(b,revision=True),
                      dict(b,presets={'qam':DEFAULT_CURVE}),dict(b,presets={'silent': []})]:
            with self.assertRaises(ValueError): validate_settings(value)
        all_presets = dict(b,presets={p:DEFAULT_CURVE for p in PRESETS})
        self.assertEqual(set(validate_settings(all_presets)['presets']),set(PRESETS))
        self.assertIn('max',validate_settings(all_presets)['presets'])
        self.assertIn('custom',validate_settings(all_presets)['presets'])

    def test_edit_or_preset_lower_curve_eventually_applies_at_constant_temperature(self):
        p=CurveControl(0,50)
        high=[[t,MAX_RPM] for t,_ in DEFAULT_CURVE]
        low=[[t,MIN_RPM] for t,_ in DEFAULT_CURVE]
        p.step(high,50,19.75);p.step(high,50,20);self.assertEqual(p.target,MAX_RPM)
        p.retarget(50,21)
        values=[p.step(low,50,i/4) for i in range(84,240)]
        self.assertEqual(values[0],MAX_RPM);self.assertEqual(values[-1],MIN_RPM)
        changes=[b-a for a,b in zip(values,values[1:]) if b!=a]
        self.assertTrue(all(-300<=c<0 for c in changes))

    def test_zero_restart_follows_curve_and_no_hidden_thermal_handover(self):
        stop=[[t,0 if i<7 else MAX_RPM] for i,(t,_) in enumerate(DEFAULT_CURVE)]
        p=CurveControl(0,45,stop)
        self.assertEqual(p.step(stop,55,2),0)
        self.assertEqual(p.step(stop,85,3),0)
        self.assertEqual(p.step(stop,100,3.25),MAX_RPM)
        self.assertEqual(p.step(stop,105,3.5),MAX_RPM)
        self.assertEqual(CurveControl(0,100,stop).target,MAX_RPM)
        self.assertEqual(p.step(stop,99,4),MAX_RPM)
        p=CurveControl(0,45,stop)
        positive=[[t,MIN_RPM if i<7 else MAX_RPM] for i,(t,_) in enumerate(DEFAULT_CURVE)]
        self.assertEqual(p.step(positive,50,10),MIN_RPM)

    def test_full_temperature_range_equal_rpm_and_one_rpm_resolution(self):
        curve=[[0,0],[1,0],[2,1500],[3,1501],[40,3073],[80,3073],[99,4799],[100,4800]]
        self.assertEqual(validate_curve(curve),curve)
        self.assertEqual(target_for(curve,0),0)
        self.assertEqual(target_for(curve,2),1500)
        self.assertEqual(target_for(curve,100),4800)
        for index in range(1,8):
            bad=copy.deepcopy(curve);bad[index][0]=bad[index-1][0]
            with self.assertRaises(ValueError):validate_curve(bad)
        for index in range(1,7):
            bad=copy.deepcopy(DEFAULT_CURVE);bad[index][1]=bad[index-1][1]-1
            with self.assertRaises(ValueError):validate_curve(bad)

    def test_settings_without_later_keys_load_with_their_defaults(self):
        old=defaults(); del old['display_unit'], old['assign_tdp_presets']
        loaded=validate_settings(old)
        self.assertEqual((loaded['display_unit'],loaded['assign_tdp_presets']),('rpm',False))

    def test_curve_points_must_be_integer_pairs(self):
        for point in ([0.5,1500],(0,1500,1),5,'ab',None):
            curve=copy.deepcopy(DEFAULT_CURVE); curve[0]=point
            with self.subTest(point=point), self.assertRaises(ValueError): validate_curve(curve)

    def test_speed_follows_the_line_between_curve_points(self):
        c=[[20,1500],[40,2500],[50,3000],[60,3500],[70,4000],[80,4400],[90,4600],[100,4800]]
        self.assertEqual(target_for(c,10),1500)
        self.assertEqual(target_for(c,30),2000)
        self.assertEqual(target_for(c,45),2750)
        self.assertEqual(target_for(c,99),4780)

    def test_cooling_on_a_curve_with_a_stop_reaches_a_real_stop_in_bounded_steps(self):
        c=TEMPLATES['silent']; p=CurveControl(0,60,c); now=0; targets=[p.target]
        for temperature in [60]*8+[50]*40+[40]*40+[30]*80:
            now+=0.25; targets.append(p.step(c,temperature,now))
        self.assertEqual(targets[-1],0)
        self.assertTrue(all(valid_rpm(t) for t in targets))
        self.assertTrue(all(a-b<=300 or b==0 for a,b in zip(targets,targets[1:])),targets)
        self.assertFalse(p.is_stalled(0,now+60),'a requested stop is not a stalled fan')

    def test_a_restarted_fan_stops_only_after_a_minute_and_five_degrees_of_cooling(self):
        c=TEMPLATES['silent']; p=CurveControl(0,30,c); now=0
        self.assertEqual(p.target,0)
        def run(temperature, seconds):
            nonlocal now
            for _ in range(int(seconds*4)): now+=0.25; p.step(c,temperature,now)
            return p.target
        self.assertEqual(run(36,1),MIN_RPM)  # Restart above the stop point.
        self.assertEqual(run(33,30),MIN_RPM,'2 °C of cooling no longer stops it (issue #11 cycling)')
        self.assertEqual(run(30,20),MIN_RPM,'5 °C of cooling, but not a minute of running yet')
        self.assertEqual(run(30,15),0)
        self.assertGreaterEqual(now,60)
        run(36,1); self.assertEqual(run(32,120),MIN_RPM,'a console that idles warm keeps the lowest speed')
        p.retarget(32,now); self.assertEqual(run(32,10),0,'a curve change still settles to a stop')

    def test_a_one_degree_dip_never_slows_the_fan(self):
        c=TEMPLATES['silent']; p=CurveControl(0,60,c); now=0
        def hold(temperature, expected, seconds=10):
            nonlocal now
            for _ in range(seconds*4):
                now+=0.25; self.assertEqual(p.step(c,temperature,now),expected,(temperature,now))
        hold(59,2100)  # right after start
        p.force_max(now); hold(99,MAX_RPM)  # after the 100°C override
        p.retarget(99,now)  # a curve change settles without a temperature fall
        for _ in range(40): now+=0.25; p.step(c,99,now)
        self.assertEqual(p.target,4760)
        hold(98,4760)

    def test_a_stopped_tach_counts_as_a_stall_only_after_twelve_seconds(self):
        p=CurveControl(0,50)
        self.assertFalse(p.is_stalled(0,12));self.assertTrue(p.is_stalled(0,12.01))

    def test_running_fan_new_higher_target_gets_ramp_grace_without_masking_a_stall(self):
        low=[[t,MIN_RPM] for t,_ in DEFAULT_CURVE];high=[[t,MAX_RPM] for t,_ in DEFAULT_CURVE]
        p=CurveControl(0,50)
        for i in range(120):p.step(low,50,i/4)
        self.assertFalse(p.is_stalled(1500,30))
        p.retarget(50,30);p.step(high,50,30);p.step(high,50,30.25)
        self.assertFalse(p.is_stalled(1500,30.25),'a previously stable low speed may ramp up')
        self.assertTrue(p.is_stalled(0,30.25),'curve edits must not hide a stopped fan')
        for i in range(122,177):p.step(high,50,i/4)
        self.assertTrue(p.is_stalled(1500,44),'high target must eventually attain speed')
        for i in range(177,200):p.step(high,50,i/4)
        self.assertLessEqual(len(p.history),49)

    def test_a_saved_curve_from_before_2_2_1_is_lifted_to_the_new_100c_floor(self):
        old=[[t,MIN_RPM] for t,_ in DEFAULT_CURVE[:7]]+[[100,MIN_RPM]]
        loaded=validate_settings(dict(defaults(),global_curve=old,presets={'silent':[*old[:7],[100,1800]]}))
        self.assertEqual(loaded['global_curve'],[*old[:7],[100,LAST_MIN_RPM]])
        self.assertEqual(loaded['presets']['silent'],[*old[:7],[100,LAST_MIN_RPM]])
        with self.assertRaises(ValueError):validate_curve(old)  # A new save still needs the floor.
        stopped=[*old[:7],[100,0]]
        with self.assertRaises(ValueError):validate_settings(dict(defaults(),global_curve=stopped))

    def test_hard_max_ramps_a_running_fan_without_masking_failure(self):
        curve=[[0,1500],[35,1500],[45,1500],[55,1500],[65,1500],[75,1500],[99,1500],[100,LAST_MIN_RPM]]
        validate_curve(curve)
        p=CurveControl(0,99,curve)
        for tick in range(1,121):p.step(curve,99,tick/4)
        self.assertEqual(p.step(curve,100,30.25),MAX_RPM)
        self.assertFalse(p.is_stalled(1500,30.25),'a running rotor cannot accelerate in the write sample')
        self.assertTrue(p.is_stalled(0,30.25),'hard maximum must not hide an already stopped rotor')
        for tick in range(122,174):
            self.assertEqual(p.step(curve,100,tick/4),MAX_RPM)
        self.assertTrue(p.is_stalled(1500,43.25),'repeated hot samples must not extend ramp grace')
        self.assertFalse(p.is_stalled(MAX_RPM,43.25))

    def test_hard_max_starts_a_stopped_fan_with_bounded_startup_grace(self):
        curve=[[0,0],[35,0],[45,0],[55,0],[65,0],[75,0],[99,0],[100,LAST_MIN_RPM]]
        validate_curve(curve)
        p=CurveControl(0,99,curve)
        for tick in range(1,121):p.step(curve,99,tick/4)
        self.assertEqual(p.step(curve,100,30.25),MAX_RPM)
        self.assertFalse(p.is_stalled(0,30.25))
        for tick in range(122,174):p.step(curve,100,tick/4)
        self.assertTrue(p.is_stalled(0,43.25),'a failed hard-max start must be detected')

    def test_independent_hard_max_adoption_preserves_acceleration_and_start_grace(self):
        from fan_guardian import adopt_hard_max
        class Readback:
            def word(self, addr):
                self.assert_address=addr
                return MAX_RPM
        for rpm in (0,1500):
            curve=[[0,rpm],[35,rpm],[45,rpm],[55,rpm],[65,rpm],[75,rpm],[99,rpm],[100,MAX_RPM]]
            p=CurveControl(0,99,curve)
            for tick in range(1,121):p.step(curve,99,tick/4)
            with self.subTest(rpm=rpm),tempfile.TemporaryDirectory() as directory:
                root=pathlib.Path(directory)
                (root/'hard-max').touch()
                (root/'owned-target.json').write_text('{"rpm":4800}')
                state={};ec=Readback()
                adopt_hard_max(ec,root,state,p,30.25)
                self.assertEqual(state['target'],MAX_RPM)
                self.assertEqual(ec.assert_address,0xC6C8)
                self.assertFalse((root/'hard-max').exists())
                self.assertFalse(p.is_stalled(rpm,30.25))
                if rpm:self.assertTrue(p.is_stalled(0,30.25))
                for tick in range(122,174):p.step(curve,100,tick/4)
                self.assertTrue(p.is_stalled(rpm,43.25))

    def test_flat_curve_startup_settles_while_temperature_increases(self):
        curve=[[t,1501 if i<7 else MAX_RPM] for i,(t,_) in enumerate(DEFAULT_CURVE)]
        p=CurveControl(0,50,curve)
        values=[p.step(curve,50+min(i/4,15),i/4) for i in range(180)]
        self.assertEqual(values[0],1501)
        self.assertEqual(values[-1],1501)
        self.assertTrue(all(b-a>=-300 for a,b in zip(values,values[1:])))

    def test_restart_uses_requested_speed_without_boost_or_dwell(self):
        stop=[[t,0] for t,_ in DEFAULT_CURVE]
        for rpm in (1500,1501,2000,4000,MAX_RPM):
            curve=[[t,rpm] for t,_ in DEFAULT_CURVE]
            p=CurveControl(0,40,stop)
            self.assertEqual(p.target,0)
            self.assertEqual(p.step(curve,40,30),rpm)
            for tick in range(1,60):self.assertEqual(p.step(curve,40,30+tick/4),rpm)

    def test_failed_start_is_bounded_and_edits_cannot_renew_grace(self):
        curve=[[t,1500] for t,_ in DEFAULT_CURVE]
        stop=[[t,0] for t,_ in DEFAULT_CURVE]
        for restart in (False,True):
            p=CurveControl(0,40,stop if restart else curve)
            start=30 if restart else 0
            p.step(curve,40,start)
            self.assertFalse(p.is_stalled(0,start+12))
            for tick in range(1,52):
                p.retarget(40,start+tick/4);p.step(curve,40,start+tick/4)
            self.assertTrue(p.is_stalled(0,start+13))
            self.assertTrue(p.is_stalled(899,start+13))
            self.assertFalse(p.is_stalled(1500,start+13))
