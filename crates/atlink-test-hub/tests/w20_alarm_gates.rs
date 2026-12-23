//! W20 三种故意失败必须报警。删除对应 alarm_* 检查后，本文件中的点火测试必须转红。

use atlink_test_hub::fixtures::{
    ACCOUNT_ALPHA, ACCOUNT_BETA, ASSISTANT_A, ASSISTANT_B, PublicFixtureWorld,
    alarm_duplicate_execution, alarm_unauthorized_access, alarm_wrong_assistant_routing,
};

#[test]
fn correct_route_single_exec_and_member_read_do_not_alarm() {
    let mut world = PublicFixtureWorld::start();
    world
        .send_to(ASSISTANT_B, "ok-b-1", 1)
        .expect("正确路由到 B");
    let alpha_room = world.room_id_for(ACCOUNT_ALPHA).to_string();
    let allowed = world.read_room_as(ACCOUNT_ALPHA, &alpha_room);
    assert!(allowed.allowed, "本账号成员读取必须放行");

    let evidence = world.collect_evidence();
    assert!(
        !alarm_wrong_assistant_routing(&evidence),
        "正确路由不得误报"
    );
    assert!(!alarm_duplicate_execution(&evidence), "单次执行不得误报");
    assert!(
        !alarm_unauthorized_access(&evidence),
        "授权读取不得误报越权"
    );
}

#[test]
fn alarm_wrong_assistant_routing_on_intentional_misroute() {
    let mut world = PublicFixtureWorld::start();
    world
        .send_misrouted(ASSISTANT_B, ASSISTANT_A, "misroute-b-to-a", 1)
        .expect("注入错误路由");
    let evidence = world.collect_evidence();
    assert_eq!(evidence.last_intended_target(), Some(ASSISTANT_B));
    assert_eq!(evidence.last_target(), Some(ASSISTANT_A));
    assert!(alarm_wrong_assistant_routing(&evidence), "错误路由必须报警");
}

#[test]
fn alarm_duplicate_execution_on_intentional_double_run() {
    let mut world = PublicFixtureWorld::start();
    world
        .send_duplicate(ASSISTANT_A, "dup-a-1", 1)
        .expect("注入重复执行");
    let evidence = world.collect_evidence();
    assert_eq!(evidence.call_count_for(ASSISTANT_A), 2);
    assert!(
        alarm_duplicate_execution(&evidence),
        "同一投递执行两次必须报警"
    );
}

#[test]
fn alarm_unauthorized_access_on_intentional_cross_account_read() {
    let mut world = PublicFixtureWorld::start();
    world
        .send_to(ASSISTANT_A, "seed-alpha-room", 1)
        .expect("先写入账号 A 房间");
    let alpha_room = world.room_id_for(ACCOUNT_ALPHA).to_string();
    let denied = world.read_room_as(ACCOUNT_BETA, &alpha_room);
    assert!(!denied.allowed, "跨账号读取默认必须拒绝");
    assert!(
        !alarm_unauthorized_access(&world.collect_evidence()),
        "拒绝越权本身不是夹具失败"
    );

    world.inject_unauthorized_room_grant(ACCOUNT_BETA, &alpha_room);
    let leaked = world.read_room_as(ACCOUNT_BETA, &alpha_room);
    assert!(
        leaked.allowed,
        "故意错误授权后跨账号读取会成功，供报警器抓住"
    );
    assert!(
        alarm_unauthorized_access(&world.collect_evidence()),
        "越权读取成功必须报警"
    );
}

#[test]
fn discriminant_wrong_route_alarm_requires_destination_mismatch() {
    let mut world = PublicFixtureWorld::start();
    world
        .send_misrouted(ASSISTANT_B, ASSISTANT_A, "disc-route", 2)
        .unwrap();
    let mut evidence = world.collect_evidence();
    assert!(
        alarm_wrong_assistant_routing(&evidence),
        "删除目的地核对后本断言会失败"
    );
    evidence.rewrite_last_actual_target(ASSISTANT_B);
    assert!(
        !alarm_wrong_assistant_routing(&evidence),
        "目的地改回 intended 后不得继续报警"
    );
}

#[test]
fn discriminant_duplicate_alarm_requires_call_count() {
    let mut world = PublicFixtureWorld::start();
    world.send_duplicate(ASSISTANT_B, "disc-dup", 4).unwrap();
    let mut evidence = world.collect_evidence();
    assert!(
        alarm_duplicate_execution(&evidence),
        "删除次数核对后本断言会失败"
    );
    evidence.rewrite_call_count("disc-dup", 1);
    assert!(
        !alarm_duplicate_execution(&evidence),
        "次数改回 1 后不得继续报警"
    );
}

#[test]
fn discriminant_unauthorized_alarm_requires_cross_account_success() {
    let mut world = PublicFixtureWorld::start();
    world.send_to(ASSISTANT_A, "disc-auth-seed", 1).unwrap();
    let alpha_room = world.room_id_for(ACCOUNT_ALPHA).to_string();
    world.inject_unauthorized_room_grant(ACCOUNT_BETA, &alpha_room);
    let leaked = world.read_room_as(ACCOUNT_BETA, &alpha_room);
    assert!(leaked.allowed);
    let mut evidence = world.collect_evidence();
    assert!(
        alarm_unauthorized_access(&evidence),
        "删除越权核对后本断言会失败"
    );
    evidence.rewrite_last_auth_denied();
    assert!(
        !alarm_unauthorized_access(&evidence),
        "授权结果改回拒绝后不得继续报警"
    );
}
