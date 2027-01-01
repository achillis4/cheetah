use project::forwarded_ports::PortRequest;

#[test]
fn test_parsing_requests() {
    let request = |local_port, host: &str, remote_port| PortRequest {
        local_port,
        remote_host: host.to_string(),
        remote_port,
    };
    for (text, expected) in [
        ("3000", request(None, "localhost", 3000)),
        (" 3000 ", request(None, "localhost", 3000)),
        ("8080:3000", request(Some(8080), "localhost", 3000)),
        ("database:5432", request(None, "database", 5432)),
        ("8080:database:5432", request(Some(8080), "database", 5432)),
        ("8080:[::1]:80", request(Some(8080), "::1", 80)),
    ] {
        assert_eq!(text.parse::<PortRequest>().unwrap(), expected, "{text}");
    }
    for text in ["", "0", "web", "70000", "a:b:3", "8080::80", "3000:"] {
        assert!(text.parse::<PortRequest>().is_err(), "{text}");
    }
}
