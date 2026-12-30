//! Exercise task workflows without loading either desktop toolkit.
use super::*;
use crate::{headless::Session, store::local_pim};

fn setup() -> Result<(Session, Model)> {
    let s = Session::new(0)?;
    local_pim::create_calendar(&s.app.paths, "Work", "")?;
    let m = Model::load(&s.db, &s.app.cfg())?;
    Ok((s, m))
}

fn create(m: &Model, title: &str, parent: Option<&TaskItem>, flow: cal::Workflow) -> TaskAction {
    TaskAction::Create(
        m.lists[0].task_list_id(),
        TaskEdit {
            title: Some(title.to_owned()),
            parent: parent.map(|p| Some(p.task.binding.clone())),
            ..Default::default()
        },
        flow,
    )
}

fn save(s: &Session, actions: &[TaskAction]) -> Result<Model> {
    cal::save_tasks(&s.app.paths, &s.app.cfg(), actions)?;
    Model::load(&s.db, &s.app.cfg())
}

#[test]
fn editing_without_planning_controls_preserves_workflow() -> Result<()> {
    let (s, m) = setup()?;
    let flow = cal::Workflow {
        estimate_minutes: Some(45),
        assignment: editor::assignment(2, "Taylor")?,
        ..Default::default()
    };
    let m = save(&s, &[create(&m, "Report", None, flow.clone())])?;
    let draft = editor::Draft {
        lists: &m.lists,
        list: m.lists.first(),
        rows: &m.items,
        notes: "",
        initial_notes: "",
        quote: None,
        parents: &[],
        parent: 0,
        original_parent: 0,
        destination: None,
        mixed_tags: false,
        tag_edits: &Default::default(),
        flag_new: false,
        project: false,
        sequential: false,
        paused: false,
        inbox: false,
        source: None,
        from_completion: false,
        skip_missed: false,
        planning: None,
        organize: false,
    };
    let today = jiff::ZonedDateTime::now().date();
    assert!(
        draft
            .actions(|k| (k == "Title").then(|| " ".into()), today)
            .is_err()
    );
    assert!(
        draft
            .actions(|k| (k == "Priority").then(|| "10".into()), today)
            .is_err()
    );
    let edits = draft.actions(|k| (k == "Title").then(|| "Revised".into()), today)?;
    let updated = save(&s, &edits)?;
    let row = &updated.items[0];
    assert_eq!(row.task.summary, "Revised");
    assert_eq!(row.workflow.estimate_minutes, flow.estimate_minutes);
    assert_eq!(row.workflow.assignment, flow.assignment);
    Ok(())
}

#[test]
fn review_and_branch_edits_preserve_surviving_children() -> Result<()> {
    let (s, m) = setup()?;
    let today = jiff::ZonedDateTime::now().date();
    let m = save(
        &s,
        &[create(
            &m,
            "Project",
            None,
            cal::Workflow {
                project: true,
                ..Default::default()
            },
        )],
    )?;
    let m = save(&s, &review::mark_reviewed(&m, &[0], today)?)?;
    assert_eq!(
        m.items[0].workflow.review,
        Some(today.checked_add(7.days())?.to_string())
    );
    let m = save(
        &s,
        &[create(&m, "Parent", m.items.first(), Default::default())],
    )?;
    let m = save(
        &s,
        &[create(&m, "Child", m.items.get(1), Default::default())],
    )?;
    assert!(review::mark_reviewed(&m, &[1], today).is_err());
    assert_eq!(
        m.move_list_actions(&[1, 2], m.lists[0].task_list_id())
            .len(),
        1
    );
    assert_eq!(m.delete_actions(vec![1], true).0, 2);
    let (count, actions) = m.delete_actions(vec![1], false);
    assert_eq!(count, 1);
    let m = save(&s, &actions)?;
    assert_eq!(m.items[1].task.summary, "Child");
    assert_eq!(m.context[1].parent, Some(0));
    Ok(())
}

#[test]
fn linked_deadlines_follow_changes_without_an_open_window_and_respect_manual_edits() -> Result<()> {
    let (s, m) = setup()?;
    let (paths, cfg) = (&s.app.paths, s.app.cfg());
    let day = jiff::ZonedDateTime::now().date().checked_add(2.days())?;
    let calendar = m.lists[0].id;
    let change = |hour: i32| -> Result<cal::Occurrence> {
        let ics = format!(
            "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:sync\nSUMMARY:Planning\nDTSTART:{}T{hour:02}0000\nDURATION:PT1H\nEND:VEVENT\nEND:VCALENDAR",
            day.strftime("%Y%m%d")
        );
        s.db.put_event(calendar, "local:sync", &hour.to_string(), &ics)?;
        planner::read_events(paths, &cfg, day, day)?
            .pop()
            .context("Missing meeting")
    };
    let due =
        |e: &cal::Occurrence| scheduling::meeting_deadline(e, None, true, 30, Timestamp::now());
    let event = change(12)?;
    let deadline = due(&event)?;
    save(
        &s,
        &[TaskAction::Create(
            m.lists[0].task_list_id(),
            TaskEdit {
                title: Some("Briefing".into()),
                deadline: Some(Some(deadline.clone())),
                ..Default::default()
            },
            cal::Workflow {
                meeting: Some(scheduling::link(&event, &deadline, 30)),
                ..Default::default()
            },
        )],
    )?;
    let later = change(14)?;
    s.app.check_linked_deadlines();
    s.app.check_linked_deadlines();
    s.wait(|| !s.app.checking_linked_deadlines());
    let m = Model::load(&s.db, &cfg)?;
    assert_eq!(m.items[0].task.deadline, Some(due(&later)?));
    assert!(meetings::update(paths, &cfg)?.is_none());
    let manual = day.checked_add(1.day())?;
    save(&s, &m.schedule_actions(&[0], manual, true)?)?;
    change(16)?;
    assert!(meetings::update(paths, &cfg)?.is_none());
    let m = Model::load(&s.db, &cfg)?;
    assert!(dates::date_text(&m.items[0].task.deadline).starts_with(&manual.to_string()));
    Ok(())
}

#[test]
fn failed_undo_keeps_history_and_the_intervening_edit() -> Result<()> {
    use std::{cell::RefCell, rc::Rc};
    let (s, m) = setup()?;
    let history = persistence::History::default();
    let result = Rc::new(RefCell::new(None));
    let output = result.clone();
    let batch = persistence::Batch::new(
        vec![create(&m, "Report", None, Default::default())],
        None,
        None,
        "Inbox",
        None,
    );
    s.app.save_task_edit(batch, history.clone(), move |r| {
        output.replace(Some(r.map(|_| ())));
    });
    s.wait(|| result.borrow().is_some());
    result.take().unwrap().map_err(anyhow::Error::msg)?;
    assert_eq!(history.len(), 1);
    let m = Model::load(&s.db, &s.app.cfg())?;
    let row = &m.items[0];
    save(
        &s,
        &[TaskAction::Edit(
            Box::new(row.clone()),
            TaskEdit {
                title: Some("Other edit".into()),
                ..Default::default()
            },
            row.workflow.clone(),
        )],
    )?;
    let output = result.clone();
    s.app.undo_task_edit(history.clone(), move |r| {
        output.replace(Some(r.map(|_| ())));
    });
    s.wait(|| result.borrow().is_some());
    assert!(result.take().unwrap().is_err());
    assert_eq!(history.len(), 1);
    assert_eq!(
        Model::load(&s.db, &s.app.cfg())?.items[0].task.summary,
        "Other edit"
    );
    Ok(())
}

#[test]
fn drop_targets_and_inline_controls_share_task_rules() -> Result<()> {
    use std::rc::Rc;
    let (s, m) = setup()?;
    let day: Date = "2027-01-14".parse()?;
    let m = save(&s, &[create(&m, "Report", None, Default::default())])?;
    assert!(m.scope_drop(&[0], "Review", day).is_err());
    assert!(
        m.scope_drop(&[0], &m.lists[0].task_list_id().id.to_string(), day)
            .is_err()
    );
    assert!(m.move_targets(&[0]).is_empty());
    assert!(
        matches!(m.scope_drop(&[0], "tag:Work", day)?.1, drag::Action::Tag(tag) if tag=="Work")
    );
    let m = Rc::new(save(&s, &m.add_tag_actions(&[0], "Work")?)?);
    assert!(m.add_tag_actions(&[0], "work")?.is_empty());
    let picker = m.date_picker(vec![0], true)?;
    let m = Rc::new(save(&s, &picker.actions(Some(TaskDate::Day(day))))?);
    assert_eq!(m.items[0].planned(), Some(day));
    assert!(m.items[0].workflow.planned.is_none());
    let picker = m.date_picker(vec![0], true)?;
    assert!(picker.actions(Some(TaskDate::Day(day))).is_empty());
    let m = save(&s, &picker.actions(None))?;
    assert!(m.items[0].planned().is_none());
    let mut row = m.items[0].clone();
    row.workflow.repeat_days = 5;
    row.workflow.from_completion = true;
    row.workflow.skip_missed = true;
    row.workflow.flagged = true;
    assert!(matches!(
        inline::repeat(row.clone(), true),
        TaskAction::Skip(_)
    ));
    let TaskAction::Edit(_, _, flow) = inline::repeat(row, false) else {
        panic!("expected recurrence edit")
    };
    assert_eq!(flow.repeat_days, 0);
    assert!(flow.flagged && !flow.from_completion && !flow.skip_missed);
    Ok(())
}

#[test]
fn workload_accounts_for_overlap_estimates_deadlines_and_reservations() -> Result<()> {
    let (s, m) = setup()?;
    let day = jiff::civil::date(2027, 1, 12);
    let at = |h, min| cal::Tz::LOCAL.resolve(day.at(h, min, 0, 0)).unwrap();
    let now = at(9, 0);
    // Both meetings together occupy 10:00–11:30. The transparent meeting is free.
    for (uid, start, transparency) in [
        ("A", "1000", "OPAQUE"),
        ("B", "1030", "OPAQUE"),
        ("C", "0900", "TRANSPARENT"),
    ] {
        let ics = format!(
            "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:{uid}\nSUMMARY:{uid}\nDTSTART:20270112T{start}00\nDURATION:PT1H\nTRANSP:{transparency}\nEND:VEVENT\nEND:VCALENDAR"
        );
        s.db.put_event(m.lists[0].id, uid, "1", &ics)?;
    }
    let events = planner::read_events(&s.app.paths, &s.app.cfg(), day, day)?;
    let task = |name: &str, minutes: Option<u16>, start: Option<Timestamp>| {
        TaskAction::Create(
            m.lists[0].task_list_id(),
            TaskEdit {
                title: Some(name.into()),
                planned: Some(Some(day)),
                ..Default::default()
            },
            cal::Workflow {
                estimate_minutes: minutes,
                work_block: start.map(|t| cal::WorkBlock {
                    start: t.as_second(),
                    minutes: 30,
                }),
                ..Default::default()
            },
        )
    };
    let mut m = save(
        &s,
        &[
            task("Brief", Some(45), None),
            task("Large", Some(120), None),
            task("Unestimated", None, None),
            task("Conflict", Some(30), Some(at(11, 15))),
            task("Too late", Some(30), None),
            task("Waiting", Some(15), None),
            task("Done", Some(60), Some(at(9, 15))),
        ],
    )?;
    for row in &mut m.items {
        match row.task.summary.as_str() {
            "Too late" => {
                row.task.deadline = Some(TaskDate::Time {
                    local: day.at(9, 20, 0, 0),
                    zone: None,
                })
            }
            "Waiting" => row.workflow.assignment = cal::Assignment::Waiting("Alex".into()),
            "Done" => row.task.done = true,
            _ => {}
        }
    }
    m.context = cal::task_context(&m.items, now);
    let p = Prefs::default();
    let plan = workload::today(&m, &p, now, (9, 12), &events)?;
    assert_eq!(plan.free_minutes, 75);
    // The 11:15 reservation loses 15 minutes to the overlapping meeting.
    assert_eq!(plan.unscheduled_minutes, 210);
    assert_eq!((plan.unestimated, plan.reserved), (1, 1));
    assert_eq!(plan.gap, Some((now, at(10, 0))));
    assert_eq!(events[plan.next_event.unwrap()].summary, "A");
    assert_eq!(plan.fits.len(), 1);
    assert_eq!(m.items[plan.fits[0]].task.summary, "Brief");
    assert_eq!(plan.conflicts.len(), 1);
    assert_eq!(m.items[plan.conflicts[0]].task.summary, "Conflict");
    let hidden = Prefs {
        exclude_today: HashSet::from([m.lists[0].task_list_id().id.to_string()]),
        ..Default::default()
    };
    let excluded = workload::today(&m, &hidden, now, (9, 12), &events)?;
    assert_eq!(
        (excluded.free_minutes, excluded.unscheduled_minutes),
        (75, 0)
    );
    assert!(excluded.fits.is_empty() && excluded.conflicts.is_empty());
    let after = workload::today(&m, &p, at(13, 0), (9, 12), &events)?;
    assert!(after.gap.is_none() && after.fits.is_empty());
    Ok(())
}
