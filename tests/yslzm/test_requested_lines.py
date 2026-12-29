"""Lines the user asked for on 2026-12-01: visible rows before their flows exist."""

from autocontrol.projects.yslzm import summary as rules
from autocontrol.projects.yslzm.catalog import CATALOG

TITLES = {
    'collection_fashion': '收集时装奖励',
    'activity_sign': '活动签到',
    'heart_gift': '心意赠礼',
    'balloon_gift': '砰砰寻礼',
    'youth_mystery': '青春迷局',
    'dress_story': '变装物语',
    'avatar_title_dots': '头像称号红点',
    'curious_blind_box': '奇趣盲盒',
    'vvanna_gift': '玩呐礼包',
    'friend_requests': '好友申请',
    'fashion_monthly': '时尚月刊',
}


def test_each_requested_line_is_an_activities_row_with_the_users_name():
    for key, title in TITLES.items():
        spec = CATALOG.tasks[key]
        assert (spec.title, spec.section, spec.kind, spec.seed) == (title, 'activities', 'job', False)
    # Own flows since 2026-12-01: 好友申请 (ignore every application), 活动签到
    # (free-activity sign-ins such as 长歌照影), 奇趣盲盒 (blind-box coins),
    # 玩呐礼包 (red envelopes) and 心意赠礼 (closed unless a period is open).
    assert rules.PLACEHOLDER_JOBS == frozenset(TITLES) - {
        'friend_requests', 'activity_sign', 'curious_blind_box', 'vvanna_gift', 'heart_gift'}
    assert set(TITLES) <= set(rules.PHASE_JOBS['activities'])


def test_unsupported_shows_as_no_flow_and_never_as_waiting_for_a_round():
    assert CATALOG.normalize('unsupported') == 'unsupported'
    result = rules.summarize_policy_phase(
        'activities',
        '2026-12-01',
        0,
        {
            'game_day': '2026-12-01',
            'execution': 'complete',
            'policy_jobs': {
                **{name: [{'status': 'closed'}] for name in rules.PHASE_JOBS['activities']},
                **{name: [{'kind': name, 'status': 'unsupported'}] for name in rules.PLACEHOLDER_JOBS},
                'friend_requests': [
                    {'kind': 'friend_requests', 'status': 'confirmed', 'operation': 'ignore'},
                    {'kind': 'friend_requests', 'status': 'cleared'},
                ],
                'activity_sign': [
                    {'kind': 'activity_checkin', 'status': 'confirmed', 'day': 7},
                    {'kind': 'activity_checkin', 'status': 'cleared', 'cleared': 7},
                ],
                'curious_blind_box': [{'kind': 'blind_box_coin', 'status': 'closed'}],
                'travel_cat': [{'kind': 'travel_cat', 'status': 'closed'}],
                'hunt_treasure': [{'kind': 'hunt_treasure', 'status': 'closed'}],
                'vvanna_gift': [{'kind': 'lottery_red_envelope', 'status': 'cleared'}],
                'heart_gift': [{'kind': 'ver_welfare', 'status': 'closed'}],
            },
        },
    )
    assert {
        name: result['policy_jobs'][name]['status'] for name in rules.PLACEHOLDER_JOBS
    } == dict.fromkeys(rules.PLACEHOLDER_JOBS, 'unsupported')
    assert result['policy_jobs']['friend_requests']['status'] == 'cleared'
    assert result['policy_jobs']['friend_requests']['confirmed_actions'] == 1
    assert result['policy_jobs']['activity_sign']['status'] == 'cleared'
    assert 'feature_problems' not in result
    assert result['execution'] == 'complete'
