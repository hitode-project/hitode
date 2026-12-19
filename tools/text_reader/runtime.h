// Complete the upstream runtime's read-only methods without its managed
// plugin, font loader, string replacement or method enumeration.
    void *create_string(std::wstring_view) override { return nullptr; }
    std::variant<monoloopinfo, il2cpploopinfo>
    loop_all_methods(std::function<void(const std::string &)>) override { return {}; }
    bool load_managed_plugin_impl() override { return false; }
    void apply_font(void *) override {}
};
