from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
from check_tls import unsafe_clients  # noqa: E402

SAFE = """use reqwest::Client;
fn client() -> Client {
    let builder = Client::builder();
    #[cfg(target_os = "android")]
    let builder = builder.tls_certs_only(system_certificates()?);
    builder.build()
}
"""


class CheckTls(unittest.TestCase):
    def lines(self, source: str) -> list[int]:
        return [number for number, _ in unsafe_clients(source)]

    def test_a_client_names_its_roots(self):
        self.assertEqual(self.lines(SAFE), [])
        self.assertEqual(self.lines(SAFE.replace("tls_certs_only", "tls_certs_merge")), [3])
        self.assertEqual(self.lines(SAFE.replace("    let builder = builder", "    // let builder = builder")), [3])

    def test_the_roots_of_another_client_do_not_count(self):
        self.assertEqual(self.lines("fn other() { reqwest::Client::new(); }\n" + SAFE), [1])
        self.assertEqual(self.lines(SAFE.replace("    let builder = Client::builder();",
                                                 "    Client::new();\n    let builder = Client::builder();")), [3])

    def test_shortcuts_make_a_client_too(self):
        self.assertEqual(self.lines("async fn f() { reqwest::get(url).await; }\n"), [1])
        self.assertEqual(self.lines("fn f() { reqwest::blocking::get(url); }\n"), [1])

    def test_marked_and_test_clients_are_left_out(self):
        self.assertEqual(self.lines("// not-android: macOS only\nreqwest::Client::new();\n"), [])
        self.assertEqual(self.lines("#[cfg(test)]\nmod tests {\n    fn f() { reqwest::Client::new(); }\n}\n"), [])


if __name__ == "__main__":
    unittest.main()
