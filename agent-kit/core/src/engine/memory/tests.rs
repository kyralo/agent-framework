use super::record::*;
use super::store::HybridMemoryStore;


        fn store() -> HybridMemoryStore {
        let dir = std::env::temp_dir().join(format!("mem-test-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos()));
        HybridMemoryStore::new(dir.join("test.db")).unwrap()
    }

    #[test]
    fn simple_note_o1_write_and_read() {
        let s = store();
        let r = MemoryRecord::simple("email", "john@example.com");
        s.store(&r).unwrap();
        assert_eq!(s.get_simple("email").unwrap(), Some("john@example.com".to_string()));
        assert_eq!(s.get_simple("nonexistent").unwrap(), None);
    }

    #[test]
    fn enhanced_note_full_text_search() {
        let s = store();
        s.store(&MemoryRecord::enhanced(
            "用户在 TechCorp 担任高级软件工程师，专注于机器学习已有三年，目前领导一个推荐系统项目，团队 5 人。",
            vec!["work".into()],
        )).unwrap();
        s.store(&MemoryRecord::enhanced(
            "用户周末喜欢用 Python 开发个人项目，特别关注数据可视化。",
            vec!["hobby".into()],
        )).unwrap();

        let results = s.recall("TechCorp 推荐系统", 5).unwrap();
        assert_eq!(results.len(), 1, "应匹配工作经历段落");
        assert!(results[0].content["text"].as_str().unwrap().contains("TechCorp"));

        let results = s.recall("Python", 5).unwrap();
        assert_eq!(results.len(), 1, "应匹配 hobby 段落");
    }

    #[test]
    fn json_card_partial_update() {
        let s = store();
        let card = MemoryRecord::json_card("work.position.title", serde_json::json!("高级工程师"));
        s.store(&card).unwrap();

        // 部分更新：只改 title，不影响其他字段
        let card2 = MemoryRecord::json_card("work.company.name", serde_json::json!("TechCorp"));
        s.store(&card2).unwrap();

        let results = s.recall("work", 10).unwrap();
        assert_eq!(results.len(), 2, "两个 JsonCard 各自独立存储");
    }

    #[test]
    fn advanced_card_entity_disambiguation() {
        let s = store();
        // 两个"张医生"：用户自己的牙医 vs 用户父亲的心脏科医生
        s.store(&MemoryRecord::advanced(
            "health",
            serde_json::json!({"doctor": "张三", "specialty": "牙科", "clinic": "仁爱口腔"}),
            "用户在 2024-03 的例行体检中提到自己常去看牙医",
            Person { name: "张三".into(), role: "牙科医生".into() },
            "my dentist",
        )).unwrap();

        s.store(&MemoryRecord::advanced(
            "health",
            serde_json::json!({"doctor": "张三", "specialty": "心脏科", "hospital": "协和医院"}),
            "用户帮父亲预约心脏检查时提到这位医生",
            Person { name: "张三".into(), role: "心脏科医生".into() },
            "father's cardiologist",
        )).unwrap();

        // 按关系消歧：找"my dentist" → 只有牙科那条
        let dentist = s.recall("my dentist", 5).unwrap();
        assert_eq!(dentist.len(), 1);
        assert!(dentist[0].content["specialty"].as_str().unwrap() == "牙科");

        // 按"心脏科"检索 → 只有心脏科那条
        let cardio = s.recall("心脏科", 5).unwrap();
        assert_eq!(cardio.len(), 1);
        assert!(cardio[0].relationship.as_deref() == Some("father's cardiologist"));
    }

    #[test]
    fn forget_by_tag() {
        let s = store();
        for i in 0..5 {
            s.store(&MemoryRecord::simple(&format!("key{i}"), &format!("val{i}"))).unwrap();
        }
        assert_eq!(s.count().unwrap(), 5);
        s.store(&MemoryRecord::enhanced("temp info", vec!["temp".into()])).unwrap();
        assert_eq!(s.count().unwrap(), 6);
        let n = s.forget_tag("temp").unwrap();
        assert_eq!(n, 1);
        assert_eq!(s.count().unwrap(), 5);
    }