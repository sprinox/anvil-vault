"""Failure-path regressions for the MCDR/AVP2 lifecycle. Run with MCDR's Python."""
import json
import sys
import tempfile
import time
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'mcdr'))
import anvil_vault
from anvil_vault.peer import Peer, Snapshot, TransportError
from anvil_vault.runtime import DEFAULTS, Runtime
from anvil_vault.setup import connect


class ComponentTests(unittest.TestCase):
    def test_snapshot_buttons_only_suggest_commands_and_keep_prime_colors(self):
        row = Snapshot(7, 100, 'manual', '备注\n第二行')
        nodes = row.component('!!vault', interactive=True, can_manage=True).to_json_object()
        serialized = json.dumps(nodes, ensure_ascii=False)
        self.assertIn('"color": "gold"', serialized)
        self.assertIn('"color": "dark_green"', serialized)
        self.assertIn('"color": "red"', serialized)
        actions = []

        def visit(value):
            if isinstance(value, dict):
                if value.get('clickEvent'):
                    actions.append(value['clickEvent'])
                for child in value.values():
                    visit(child)
            elif isinstance(value, list):
                for child in value:
                    visit(child)

        visit(nodes)
        self.assertEqual({item['action'] for item in actions}, {'suggest_command'})
        self.assertEqual({item['value'] for item in actions}, {
            '!!vault show 7', '!!vault back 7', '!!vault delete 7',
        })
        console = row.component('!!vault')
        self.assertNotIn('clickEvent', json.dumps(console.to_json_object()))
        self.assertIn('\\n', console.to_plain_text())

    def test_backup_report_is_bound_to_request_and_snapshot(self):
        peer = Peer(dict(DEFAULTS, instance='a' * 32))
        peer.message = Mock(return_value=('info', '8 2 4096 0'))
        self.assertEqual(peer.backup_report('fresh', 8), (2, 4096, 0))
        peer.message.assert_called_once_with('fresh', 'backup-report', 'world-backup-report', peer.instance, 'fresh')
        with self.assertRaises(ValueError):
            peer.backup_report('fresh', 7)
        peer.message.return_value = ('info', '-')
        self.assertIsNone(peer.backup_report('old', 7))

    def test_reader_sees_details_but_no_management_actions(self):
        row = Snapshot(8, 100, 'rollback-protection', '')
        component = row.component('!!customvault', interactive=True, can_manage=False)
        self.assertIn('!!customvault show 8', json.dumps(component.to_json_object()))
        self.assertNotIn('[>]', component.to_plain_text())
        self.assertNotIn('[x]', component.to_plain_text())


class LifecycleTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.game = Mock()
        self.game.get_data_folder.return_value = self.tmp.name
        self.game.get_plugin_instance.return_value = None
        self.game.get_server_pid.return_value = 42
        self.game.is_server_running.return_value = self.game.is_server_startup.return_value = True
        self.cfg = dict(DEFAULTS, instance='a' * 32, save_timeout_seconds=1, countdown_seconds=0)
        self.rt = Runtime(self.game, self.cfg)
        self.rt.lifecycle(None)
        self.rt.peer = Mock(instance=self.cfg['instance'], repo='/repo')
        self.rt.peer.active.return_value = '-'
        self.rt.peer.warning.return_value = ''
        self.rt.peer.backup_report.return_value = (4, 4096, 256)
        self.rt.peer.snapshot.return_value = Snapshot(1, 100, 'manual', '')
        self.rt.confirm = Mock()
        self.game.execute.side_effect = self.ack
        self.src = Mock()
        self.src.is_player = True

    def test_custom_relative_paths_pending_and_bound_repository(self):
        folder = Path(self.tmp.name).resolve()
        world = folder / 'server' / 'survival'
        world.mkdir(parents=True)
        (world.parent / 'server.properties').write_text('level-name=survival\n', encoding='utf8')
        self.game.get_mcdr_config.return_value = {'working_directory': str(world.parent)}
        (folder / 'bin').mkdir()
        exe = folder / 'bin' / 'av'
        exe.touch()
        repo = folder / 'history' / 'repo'
        cfg = dict(DEFAULTS, executable='bin/av', repository='history/repo')
        rt = Runtime(self.game, cfg)
        self.assertEqual(Path(rt.peer.exe), exe)
        self.assertEqual(Path(rt.peer.repo), repo)
        rt.peer.run = Mock(side_effect=['', 'ready', 'AVP2\t' + 'a' * 32 + '\t-\tinfo\tinfo\t-'])
        rt.journal.save({'id': 'old'}, 'prepare')
        with self.assertRaisesRegex(ValueError, 'pending.json'):
            connect(rt)
        rt.peer.run.assert_not_called()
        rt.journal.clear()
        connect(rt)
        self.assertEqual([c.args for c in rt.peer.run.call_args_list],
                         [('init', repo), ('start', repo, world), ('ctl', repo, 'world-info')])
        self.assertEqual(self.game.save_config_simple.call_args.args[0]['repository'], 'history/repo')
        rt.peer.run.reset_mock(side_effect=True)
        rt.peer.run.side_effect = TransportError('offline')
        with self.assertRaises(TransportError):
            connect(rt)
        rt.peer.run.assert_called_once_with('ctl', str(repo), 'ensure-running', 'a' * 32)

    def test_pinned_group_refuses_missing_or_changed_binding(self):
        folder = Path(self.tmp.name)
        self.game.get_mcdr_config.return_value = {'working_directory': str(folder)}
        for name in ('world', 'nether', 'other'):
            (folder / name).mkdir()
        exe = folder / 'backend'
        exe.touch()
        cfg = dict(DEFAULTS, executable='backend', instance='a' * 32, extra_worlds=['other'])
        rt = Runtime(self.game, cfg)
        roots = json.dumps([str(folder / 'world'), str(folder / 'nether')])
        rt.peer.message = Mock(side_effect=[('info', '-'), ('info', roots)] * 2)
        anvil_vault.connect_or_log(rt)
        self.assertFalse(rt.peer.instance)
        rt.cfg['extra_worlds'] = ['nether']
        connect(rt)
        self.assertEqual(rt.peer.instance, cfg['instance'])

    def ack(self, cmd):
        text = {'save-off': 'Automatic saving is now disabled', 'save-all flush': 'Saved the game',
                'save-on': 'Automatic saving is now enabled'}[cmd]
        self.rt.info(SimpleNamespace(is_from_server=True, is_user=False, content=text))

    def stop(self, code):
        self.game.is_server_running.return_value = False
        self.game.get_server_pid.return_value = None
        self.rt.lifecycle(code)
        return True

    def test_game_stop_and_plugin_unload_keep_daemon_available(self):
        with patch.object(anvil_vault, 'runtime', self.rt):
            anvil_vault.on_server_stop(self.game, 0)
            self.assertFalse(self.rt.closed.is_set())
            anvil_vault.on_unload(self.game)
        self.assertTrue(self.rt.closed.is_set())
        self.rt.peer.message.assert_not_called()

    def test_mcdr_stop_transport_failure_logs_request_and_preserves_pending(self):
        self.rt.peer.message.side_effect = TransportError('offline')
        self.rt.journal.save({'id': 'pending-world-job'}, 'prepare')
        with patch.object(anvil_vault, 'runtime', self.rt):
            anvil_vault.on_mcdr_stop(self.game)
            anvil_vault.on_unload(self.game)
        self.rt.peer.message.assert_called_once()
        request, op, verb, instance, job, arg = self.rt.peer.message.call_args.args
        self.assertEqual((op, verb, instance, job, arg),
                         ('stop', 'world-admin-submit', self.cfg['instance'], request, 'stop'))
        self.assertIn(request, self.game.logger.warning.call_args.args[0])
        self.assertTrue(self.rt.journal.path.exists())

    def test_rejects_retired_snapshot_kind(self):
        with self.assertRaises(ValueError):
            Snapshot.parse("1\t100\tlegacy\t")

    def test_already_off_and_on_with_previous_default_config(self):
        cfg = dict(self.cfg, save_off_regex=['(?:System chat: )?Automatic saving is now disabled'],
                   save_on_regex=['(?:System chat: )?Automatic saving is now enabled'])
        rt = Runtime(self.game, cfg)
        rt.peer = self.rt.peer
        rt.peer.message.side_effect = [('done', '7'), ('released', '7')]
        def ack(cmd):
            text = {'save-off': 'Saving is already turned off', 'save-all flush': 'Saved the game',
                    'save-on': 'System chat: Saving is already turned on'}[cmd]
            if cmd == 'save-all flush':
                rt.peer.message.assert_not_called()
            rt.info(SimpleNamespace(is_from_server=True, is_user=False, content=text))
        self.game.execute.side_effect = ack
        _, text = rt.world(self.src)
        self.assertIn('#7', text.to_plain_text())
        self.assertIn('4 个文件，共 4.00 KiB，分卷新增 256 B', text.to_plain_text())
        self.assertEqual([c.args[0] for c in self.game.execute.call_args_list],
                         ['save-off', 'save-all flush', 'save-on'])
        self.assertFalse(rt.journal.path.exists())

    def test_online_backup_waits_after_flush_ack(self):
        self.cfg['post_save_delay_ms'] = 40
        def ack(cmd):
            if cmd == 'save-all flush':
                self.flush_at = time.monotonic()
            self.ack(cmd)
        self.game.execute.side_effect = ack
        def submit(*args):
            if args[2] == 'world-submit':
                self.assertGreaterEqual(time.monotonic() - self.flush_at, 0.04)
                self.assertEqual([call.args[0] for call in self.game.execute.call_args_list],
                                 ['save-off', 'save-all flush'])
                return 'done', '7'
            return 'released', '7'
        self.rt.peer.message.side_effect = submit
        self.rt.world(self.src, automatic=True)
        self.assertFalse(self.rt.journal.path.exists())

    def test_shutdown_during_post_save_delay_prevents_submit(self):
        self.cfg['post_save_delay_ms'] = 60000
        wait = self.rt.cv.wait_for
        def interrupt(predicate, timeout):
            if timeout == 60:
                self.rt.close()
            return wait(predicate, timeout)
        with patch.object(self.rt.cv, 'wait_for', side_effect=interrupt):
            with self.assertRaisesRegex(RuntimeError, '卸载'):
                self.rt.world(self.src)
        self.rt.peer.message.assert_not_called()
        self.assertEqual(json.loads(self.rt.journal.path.read_text())['phase'], 'prepare')

    def test_save_timeout_and_reload(self):
        def chat(cmd):
            if cmd == 'save-off':
                self.ack(cmd)
            else:
                self.rt.info(SimpleNamespace(is_from_server=True, is_user=True, content='Saved the game'))
        self.game.execute.side_effect = chat
        with self.assertRaisesRegex(RuntimeError, '未收到'):
            self.rt.world(self.src)
        self.rt.peer.message.assert_not_called()
        self.rt.close()
        fresh = Runtime(self.game, self.cfg)
        rejected = Mock()
        fresh.launch(self.src, '备份', rejected)
        rejected.assert_not_called()
        self.src.reply.assert_called_once()
        self.assertEqual(json.loads(fresh.journal.path.read_text())['phase'], 'prepare')

    def test_missing_size_report_after_release_does_not_hold_world(self):
        self.rt.peer.message.side_effect = [('done', '7'), ('released', '7')]
        def unavailable(request, sid):
            self.assertFalse(self.rt.journal.path.exists())
            self.game.execute.assert_called_with('save-on')
            raise TransportError('offline')
        self.rt.peer.backup_report.side_effect = unavailable
        _, message = self.rt.world(self.src)
        self.assertIn('备份完成 #7', message.to_plain_text())
        self.assertIn('统计不可用', message.to_plain_text())

    def test_mirror_warning_cannot_block_or_repeat_save_on(self):
        self.rt.peer.message.side_effect = [('done', '7'), ('released', '7')]
        self.rt.peer.warning.return_value = 'metadata mirror needs repair'
        notify, message = self.rt.world(self.src)
        notify(message)
        broadcasts = [c.args[0].to_plain_text() for c in self.game.broadcast.call_args_list]
        self.assertEqual(sum('备份 #7 提示：metadata mirror needs repair' in text for text in broadcasts), 1)
        self.src.reply.assert_not_called()
        self.game.logger.warning.assert_called_once()
        self.assertFalse(self.rt.journal.path.exists())
        self.assertEqual([c.args[0] for c in self.game.execute.call_args_list],
                         ['save-off', 'save-all flush', 'save-on'])

    def test_submit_and_release_lost_keep_uuid_and_single_callback(self):
        self.rt.peer.message.side_effect = [TransportError(), ('running', ''), ('done', '7'),
                                            TransportError(), ('released', '7')]
        self.rt.world(self.src, automatic=True)
        calls = [c.args for c in self.rt.peer.message.call_args_list]
        self.assertEqual(calls[0], calls[1])
        self.assertEqual(calls[-2], calls[-1])
        self.assertEqual({c[0] for c in calls}, {calls[0][0]})
        self.assertEqual(calls[0][1], 'backup automatic -')
        self.assertEqual([c.args[0] for c in self.game.execute.call_args_list], ['save-off', 'save-all flush', 'save-on'])
        self.assertFalse(self.rt.journal.path.exists())

    def test_strict_policy_applies_to_online_backup(self):
        self.cfg['verify_on_backup'] = True
        self.rt.peer.message.side_effect = [('done', '7'), ('released', '7')]
        self.rt.world(self.src)
        self.assertEqual(self.rt.peer.message.call_args_list[0].args[1], 'backup-strict')

    def test_writer_still_active_after_flush_keeps_request_and_save_off(self):
        self.rt.peer.message.side_effect = [('running', ''), ('failed', 'source kept changing: hot.dat')]
        with self.assertRaisesRegex(RuntimeError, 'hot.dat'):
            self.rt.world(self.src)
        self.assertEqual([c.args[0] for c in self.game.execute.call_args_list], ['save-off', 'save-all flush'])
        self.assertTrue(self.rt.journal.path.exists())
        self.assertEqual(self.rt.peer.message.call_count, 2)

    def test_wrong_terminal_receipt_holds_world(self):
        self.rt.peer.message.return_value = ('uncertain', 'check disk')
        with self.assertRaisesRegex(RuntimeError, 'uncertain'):
            self.rt.world(self.src)
        self.assertEqual(self.game.execute.call_count, 2)
        self.assertTrue(self.rt.journal.path.exists())
        self.assertEqual(self.rt.peer.message.call_count, 1)

    def test_disabled_back_has_no_side_effects(self):
        for target in (0, 1):
            self.rt.peer.active.side_effect = TransportError('rollback disabled (--no-rollback)')
            with self.assertRaisesRegex(TransportError, '--no-rollback'):
                self.rt.world(self.src, target=target)
            self.rt.peer.active.assert_called_with(rollback=True)
            self.rt.peer.latest.assert_not_called()
            self.rt.peer.snapshot.assert_not_called()
            self.rt.confirm.assert_not_called()
            self.game.stop.assert_not_called()
            self.rt.peer.message.assert_not_called()
            self.assertFalse(self.rt.journal.path.exists())

    def test_rollback_rechecks_policy_after_confirmation(self):
        self.rt.peer.active.side_effect = ['-', TransportError('rollback disabled (--no-rollback)')]
        with self.assertRaisesRegex(TransportError, '--no-rollback'):
            self.rt.world(self.src, target=1)
        self.rt.confirm.assert_called_once()
        self.rt.peer.active.assert_called_with(rollback=True)
        self.game.stop.assert_not_called()
        self.assertFalse(self.rt.journal.path.exists())

    def test_nonzero_stop_never_submits(self):
        self.game.stop.side_effect = lambda: self.stop(9)
        with self.assertRaisesRegex(RuntimeError, '退出码 9'):
            self.rt.world(self.src, target=1)
        self.rt.peer.message.assert_not_called()
        self.game.start.assert_not_called()

    def test_wrong_rollback_target_does_not_restart(self):
        self.game.stop.side_effect = lambda: self.stop(0)
        self.rt.peer.message.return_value = ('done', 'target=2 protection=3')
        with self.assertRaises(ValueError):
            self.rt.world(self.src, target=1)
        self.game.start.assert_not_called()
        self.assertTrue(self.rt.journal.path.exists())

    def test_rollback_completion_is_logged_without_writing_to_starting_jvm(self):
        self.game.stop.side_effect = lambda: self.stop(0)
        self.rt.peer.message.side_effect = [('done', 'target=1 protection=2'), ('released', '')]
        notify, message = self.rt.world(self.src, target=1)
        notify(message)
        self.game.start.assert_called_once()
        self.game.logger.info.assert_called_once_with('已回滚到 #1，回滚前的世界保存在 #2')
        self.game.broadcast.assert_not_called()
        self.assertFalse(self.rt.journal.path.exists())

    def test_stopped_stays_stopped(self):
        self.stop(0)
        self.rt.peer.message.side_effect = [('done', 'target=1 protection=2'), ('released', '')]
        self.rt.world(self.src, target=1)
        self.game.stop.assert_not_called()
        self.game.start.assert_not_called()

    def test_offline_manual_after_clean_shutdown(self):
        self.stop(0)
        self.rt.peer.message.side_effect = [('done', '5'), ('released', '')]
        self.rt.world(self.src)
        self.game.execute.assert_not_called()
        self.game.start.assert_not_called()

    def test_validate_reports_progress_and_preserves_the_backend_failure(self):
        self.rt.peer.message.side_effect = [('running', 'objects=120/300'), ('failed', 'object 124: checksum mismatch')]
        clock = iter(range(0, 600, 35))
        with patch('anvil_vault.runtime.time.monotonic', side_effect=lambda: next(clock)):
            with self.assertRaisesRegex(RuntimeError, 'object 124: checksum mismatch'):
                self.rt.maintenance(self.src)
        replies = ' '.join(str(call.args[0]) for call in self.src.reply.call_args_list)
        self.assertIn('对象校验已完成 120 / 300', replies)
        self.assertNotIn('仓库校验通过', replies)
        self.assertFalse(self.rt.journal.path.exists())

    def test_foreign_confirm_rejected(self):
        self.rt.prompt = {'state': 'open', 'owner': self.src}
        self.rt.decision(Mock(), 'confirm')
        self.assertEqual(self.rt.prompt['state'], 'open')
        self.rt.decision(self.src, 'confirm')
        self.assertEqual(self.rt.prompt['state'], 'confirmed')

    def test_latest_page_skips_protection_and_holes(self):
        peer = Peer(self.cfg)
        peer.message = Mock(return_value=('done', '21\n2\t100\tmanual\t'))
        self.assertEqual(peer.page(3, False), ([Snapshot(2, 100, 'manual', '')], 21))
        peer.message.assert_called_once_with('3', 'page', 'world-page', peer.instance, '3', 'normal')
        peer.message.return_value = ('done', '1\n50\t100\trollback-protection\t')
        self.assertEqual(peer.page(1, True)[0][0].id, 50)
        with self.assertRaises(ValueError):
            peer.latest()

    def test_time_order_and_import_guard(self):
        peer = Peer(self.cfg)
        rows = [Snapshot(1, 500, 'imported', 'newer'), Snapshot(2, 100, 'manual', 'older')]
        peer.message = Mock(return_value=('done', '2\n1\t500\timported\t6e65776572\n2\t100\tmanual\t6f6c646572'))
        self.assertEqual(peer.latest(), rows[0])
        peer.message.assert_called_once()
        self.assertEqual(peer.page(1, False)[0], rows)
        self.rt.peer.latest.return_value = rows[0]
        with self.assertRaisesRegex(RuntimeError, 'allow_imported_rollback'):
            self.rt.world(self.src, target=0)
        self.game.stop.assert_not_called()
        self.assertFalse(self.rt.journal.path.exists())

    def test_idle_last_player_and_restart(self):
        self.assertTrue(self.rt.want_scheduled_backup())
        self.rt.peer.message.side_effect = [('done', '6'), ('released', ''), ('done', '7'), ('released', '')]
        self.rt.world(self.src, automatic=True)
        self.assertFalse(self.rt.want_scheduled_backup())
        self.rt.player('alex', True)
        self.assertTrue(self.rt.want_scheduled_backup())
        self.rt.player('alex', False)
        self.assertTrue(self.rt.want_scheduled_backup())
        self.rt.world(self.src, automatic=True)
        self.assertFalse(self.rt.want_scheduled_backup())
        self.rt.lifecycle(0)
        self.rt.lifecycle(None)
        self.assertTrue(self.rt.want_scheduled_backup())

    def test_reload_waits_for_trusted_empty_list(self):
        self.rt.players_known = False
        self.rt.peer.message.side_effect = [('done', '7'), ('released', '')]
        self.game.execute.side_effect = lambda cmd: None if cmd == 'list' else self.ack(cmd)
        self.rt.world(self.src, automatic=True)
        self.assertEqual(self.game.execute.call_args_list[0].args, ('list',))
        empty = 'There are 0 of a max of 20 players online: '
        self.rt.info(SimpleNamespace(is_from_server=True, is_user=True, content=empty))
        self.assertTrue(self.rt.want_scheduled_backup())
        self.rt.info(SimpleNamespace(is_from_server=True, is_user=False, content=empty))
        self.assertFalse(self.rt.want_scheduled_backup())

    def test_leave_during_backup_and_preflight_failure_do_not_consume_idle_backup(self):
        self.rt.player('alex', True)
        def execute(cmd):
            if cmd == 'save-on':
                self.rt.player('alex', False)
            self.ack(cmd)
        self.game.execute.side_effect = execute
        self.rt.peer.message.side_effect = [('done', '7'), ('released', '')]
        self.rt.world(self.src, automatic=True)
        self.assertTrue(self.rt.want_scheduled_backup())
        self.rt.peer.active.return_value = 'busy'
        with self.assertRaises(RuntimeError):
            self.rt.world(self.src, automatic=True)
        self.assertTrue(self.rt.want_scheduled_backup())

    def test_busy_tick_is_not_replayed_when_writer_finishes(self):
        self.rt.interval_start = 0
        self.rt.writer = '备份'
        with patch('anvil_vault.runtime.time.monotonic', side_effect=[60, 119, 120, 121, 180]), patch('anvil_vault.runtime.threading.Thread') as worker:
            self.rt.schedule_tick(60)
            self.rt.writer = None
            self.rt.schedule_tick(60)
            self.rt.journal.save({'id': 'unreleased'}, 'prepare')
            self.rt.schedule_tick(60)
            self.rt.journal.clear()
            self.rt.schedule_tick(60)
            worker.assert_not_called()
            self.rt.schedule_tick(60)
            worker.return_value.start.assert_called_once()

    def test_automatic_warning_is_broadcast_and_logged(self):
        self.rt.peer.warning.return_value = 'path changed'
        self.rt.peer.message.side_effect = [('done', '7'), ('released', '')]
        self.rt.world(self.src, automatic=True)
        self.game.broadcast.assert_called_once()
        self.assertIn('备份 #7 提示：path changed', self.game.broadcast.call_args.args[0].to_plain_text())
        self.src.reply.assert_not_called()
        self.assertIn('path changed', self.game.logger.warning.call_args.args[0])


if __name__ == '__main__':
    unittest.main()
