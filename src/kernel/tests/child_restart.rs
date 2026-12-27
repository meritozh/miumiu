//! The only durable handoff is a paired ChildEnd and child TurnEnd.
//! An Owner verdict appends evidence without rewriting either terminal record.
use super::*;
use crate::{
    agents::acp::peer::{Prompted, Script},
    llm::providers::mock::MockStreamEvent as Mock,
};
use crash::{accepted, interrupt_tree, reopen, runtime, Boundary, Interrupted};
use delegation::{child, ended, expert_call};
use miumiu_core::entry::{Ask, ModelItem, Outcome, ToolResult};

fn builtin(cwd: &Path, answer: Mock) -> (Drivers, MockModel) {
    let model = MockModel::from_stream_turns([
        vec![Mock::tool_call(
            "delegate",
            "delegate",
            serde_json::json!({"task":"read"}),
        )],
        vec![answer, Mock::final_response_with_total_tokens(12)],
    ]);
    (
        Drivers {
            tools: Arc::new(children::Family(Echo::read())),
            ..drivers(cwd, model.clone())
        },
        model,
    )
}

fn returned(rows: &[Record], expected: Outcome) -> &str {
    let (_, id) = child(rows);
    let mut returns = rows.iter().filter_map(|r| match &r.entry {
        Entry::ChildEnd {
            call,
            outcome,
            summary,
            ..
        } => {
            assert_eq!(*call, id);
            assert_eq!(*outcome, expected);
            Some(summary.as_str())
        }
        _ => None,
    });
    let text = returns.next().unwrap();
    assert!(returns.next().is_none());
    text
}

#[test]
fn a_turn_cut_off_while_its_child_ran_takes_the_childs_answer_at_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (drivers, model) = builtin(dir.path(), Mock::text("checked"));
    let cut = crash::interrupt(&path, drivers.clone(), chat(dir.path()), |e| {
        matches!(e, Entry::ChildEnd { .. })
    });
    let kernel = reopen(&path, drivers, &cut);
    runtime().block_on(async{
        let page=kernel.watch(cut.id,None).next().await.unwrap();
        assert_eq!(page.cursor.0,cut.cursor.0+1);
        ended(&page.records,Outcome::Interrupted);
        assert_eq!(returned(&page.records,Outcome::Completed),"checked");
        let rows=kernel.watch(child(&page.records).0,None).next().await.unwrap().records;
        assert!(matches!(rows.last().unwrap().entry,Entry::TurnEnd{outcome:Outcome::Completed,usage} if usage.total_tokens==Some(12)));
        assert!(kernel.inbox(None).next().await.unwrap().gates.is_empty());
        assert_eq!(model.request_count(),2);
        kernel.shutdown().await.unwrap();
    });
}

#[test]
fn a_turn_cut_off_before_its_child_began_ends_with_no_effect_at_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (drivers, model) = builtin(dir.path(), Mock::text("never"));
    // Intent, Child and admission are one batch. Stop just before that write.
    let Interrupted { root, cut, .. } = interrupt_tree(
        &path,
        drivers.clone(),
        chat(dir.path()),
        Boundary::Before(|e| matches!(e, Entry::Child { .. })),
    );
    let Entry::Model { items, .. } = &cut.record.entry else {
        panic!()
    };
    let [ModelItem::ToolCall { call, .. }] = items.as_slice() else {
        panic!()
    };
    let kernel = reopen(&path, drivers, &cut);
    runtime().block_on(async{
        let rows=kernel.watch(root,None).next().await.unwrap().records;
        ended(&rows,Outcome::Interrupted);
        assert!(!rows.iter().any(|r|matches!(r.entry,Entry::Child{..}|Entry::Intent(_)|Entry::Gate{..})));
        assert!(matches!(rows[rows.len()-2].entry,Entry::Outcome{attempt:0,call:id,result:ToolResult::Interrupted} if id==*call));
        assert_eq!(kernel.reader.read(|db|Ok((db.sessions().count(),db.claims().count()))).await.unwrap(),(1,0));
        assert_eq!(model.request_count(),1);
        kernel.shutdown().await.unwrap();
    });
}

#[test]
fn a_restart_closes_a_delegated_read_in_its_own_turn() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (drivers, model) = builtin(dir.path(), children::echo("block"));
    let Interrupted { root, cut, .. } = interrupt_tree(
        &path,
        drivers.clone(),
        chat(dir.path()),
        Boundary::After(|e| matches!(e,Entry::Intent(i) if i.policy.tool=="echo")),
    );
    let kernel = reopen(&path, drivers, &cut);
    runtime().block_on(async {
        let page = kernel.watch(root, None).next().await.unwrap();
        assert_eq!(page.cursor.0, cut.cursor.0 + 1);
        assert_eq!(child(&page.records).0, cut.id);
        ended(&page.records, Outcome::Interrupted);
        assert!(returned(&page.records, Outcome::Interrupted).contains("Interrupted"));
        let tail = kernel
            .watch(cut.id, Some(cut.record.seq))
            .next()
            .await
            .unwrap();
        assert_eq!(tail.cursor, page.cursor);
        assert_eq!(tail.records.len(), 2);
        assert!(matches!(
            tail.records[0].entry,
            Entry::Outcome {
                attempt: 1,
                result: ToolResult::Interrupted,
                ..
            }
        ));
        ended(&tail.records, Outcome::Interrupted);
        assert!(kernel.inbox(None).next().await.unwrap().gates.is_empty());
        assert_eq!(model.request_count(), 2);
        kernel.shutdown().await.unwrap();
    });
}

fn uncertain_child(boundary: Boundary, resolution: Resolution) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (mut drivers, agent) = external::peer(
        dir.path(),
        Script::answering([Prompted::UntilCancelled {
            chunk: "unfinished",
        }]),
    );
    let model = MockModel::from_stream_turns([vec![expert_call()]]);
    drivers.model = Arc::new(model.clone());
    drivers.tools = Arc::new(children::Family::default());
    let Interrupted {
        root,
        cut,
        request,
        receipt,
    } = interrupt_tree(
        &path,
        drivers.clone(),
        control::required(dir.path()),
        boundary,
    );
    let kernel = reopen(&path, drivers, &cut);
    runtime().block_on(async{
        let parent=kernel.watch(root,None).next().await.unwrap();
        assert_eq!(parent.cursor.0,cut.cursor.0+1);
        let (id,_)=child(&parent.records);
        assert_eq!(id,cut.id);
        ended(&parent.records,Outcome::Interrupted);
        assert_eq!(returned(&parent.records,Outcome::Interrupted),ToolResult::EffectUnknown.text());
        let page=kernel.watch(id,None).next().await.unwrap();
        assert_eq!(parent.cursor,page.cursor);
        assert_eq!(page.records.iter().any(|r|accepted(&r.entry)),matches!(boundary,Boundary::After(_)));
        assert!(matches!(page.records.last().unwrap().entry, Entry::TurnEnd{outcome:Outcome::Interrupted,usage} if usage.total_tokens.is_none()));
        let inbox=kernel.inbox(None).next().await.unwrap();
        let [(gate,row)]=inbox.gates.as_slice() else{panic!("{inbox:?}")};
        assert_eq!((row.root,row.session),(root,id));
        let Ask::ConfirmEffect{call,claim}=&row.gate.ask else{panic!()};
        assert!(page.records.iter().any(|r|matches!(r.entry,Entry::Outcome{call:c,result:ToolResult::EffectUnknown,..} if *call==c)));
        let kernel=kernel.reopen(path.clone()).await.unwrap();
        assert_eq!(kernel.submit(root,request.clone()).await.unwrap(),receipt);
        assert_eq!(kernel.inbox(None).next().await.unwrap().gates,inbox.gates);
        let held=kernel.reader.read(|db|Ok(db.claims().collect::<Result<Vec<_>,_>>()?)).await.unwrap();
        assert_eq!(held,[mmdb::store::Claim{session:id,turn:1,resource:claim.clone()}]);
        assert_eq!(kernel.purge(root,None).await.unwrap().blocked,[id]);
        let evidence=match resolution {
            Resolution::Applied=>"saw the edit",
            Resolution::Absent=>"verified no change",
            Resolution::AbandonedWithRisk=>"cannot verify the edit",
        };
        kernel.resolve(*gate,evidence.into(),resolution).await.unwrap();
        let kernel=kernel.reopen(path).await.unwrap();
        assert_eq!(kernel.submit(root,request).await.unwrap(),receipt);
        assert_eq!(kernel.watch(root,None).next().await.unwrap().records,parent.records);
        let history=kernel.watch(id,None).next().await.unwrap().records;
        assert_eq!(history[..page.records.len()],page.records);
        assert!(matches!(&history.last().unwrap().entry,Entry::Verdict{gate:g,answer:Answer::Resolved{resolution:r,evidence:text},..} if *g==*gate && *r==resolution && text==evidence));
        assert!(kernel.inbox(None).next().await.unwrap().gates.is_empty());
        assert_eq!(kernel.reader.read(|db|Ok(db.claims().count())).await.unwrap(),0);
        assert_eq!(model.request_count(),1);
        assert_eq!(agent.seen.lock().unwrap().prompts.len(),1);
        kernel.shutdown().await.unwrap();
    });
}

#[test]
fn a_child_call_in_doubt_stays_so_across_a_restart() {
    uncertain_child(Boundary::After(accepted), Resolution::AbandonedWithRisk);
}

#[test]
fn a_turn_whose_child_is_in_doubt_follows_the_childs_reconciliation() {
    uncertain_child(Boundary::After(accepted), Resolution::Absent);
}

#[test]
fn a_turn_whose_unacknowledged_child_the_owner_reconciled_takes_that_end() {
    uncertain_child(Boundary::Before(accepted), Resolution::Applied);
}
