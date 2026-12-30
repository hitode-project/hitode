// Offline x86 / amd64 (LLP64) projection of Microsoft's Windows.Win32.winmd. No runtime dependencies.
using System;
using System.Collections.Generic;
using System.Collections.Immutable;
using System.IO;
using System.Linq;
using System.Reflection;
using System.Reflection.Metadata;
using System.Reflection.PortableExecutable;
using System.Text;

public static class AbiMetadata
{
    public enum TargetArch
    {
        X86,
        Amd64,
    }

    sealed record ArchSpec(
        TargetArch Arch,
        string Name,
        int SupportedArchMask,
        int PointerSize,
        int PointerAlign,
        int StackSlotBytes,
        string UnsignedPtrRust,
        string SignedPtrRust,
        string UnsignedPtrKind,
        string SignedPtrKind,
        int DefaultPacking)
    {
        // Win32Metadata SupportedArchitectureAttribute flags: X86 = 1, X64 = 2.
        // MSVC default struct member alignment (/Zp) is 8 on x86 and 16 on amd64.
        public static readonly ArchSpec X86 = new(
            TargetArch.X86, "x86", 1, 4, 4, 4, "u32", "i32", "u32", "i32", 8);

        // Windows AMD64 uses the LLP64 model: pointers, SIZE_T, and HANDLE are
        // 8 bytes (8-byte aligned), while DWORD, LONG, INT, BOOL, and HRESULT stay 4 bytes.
        public static readonly ArchSpec Amd64 = new(
            TargetArch.Amd64, "amd64", 2, 8, 8, 8, "u64", "i64", "u64", "i64", 16);

        public static ArchSpec FromName(string arch) => (arch ?? "x86").ToLowerInvariant() switch
        {
            "x86" => X86,
            "amd64" or "x64" or "x86_64" => Amd64,
            _ => throw new ArgumentException("Unsupported target architecture: " + arch, nameof(arch)),
        };

        public static ArchSpec FromEnum(TargetArch arch) => arch switch
        {
            TargetArch.X86 => X86,
            TargetArch.Amd64 => Amd64,
            _ => throw new ArgumentOutOfRangeException(nameof(arch), arch, "Unsupported target architecture"),
        };

        public int ParameterSlots(Ty type) => Arch == TargetArch.Amd64
            ? (type.Size == 0 ? 0 : 1)
            : Round(type.Size, StackSlotBytes) / StackSlotBytes;

        public bool EmitsX86GuestArg => Arch == TargetArch.X86;
    }

    public static bool PassesAggregateIndirectly(string arch, int size) =>
        ArchSpec.FromName(arch).Arch == TargetArch.Amd64 && size is not (1 or 2 or 4 or 8);

    public static (int PointerSize, int PointerAlign, int DwordSize, int LongSize, int HresultSize, int SizeTSize, int HandleSize) TargetWidths(string arch = "x86")
    {
        var spec = ArchSpec.FromName(arch);
        return (spec.PointerSize, spec.PointerAlign, 4, 4, 4, spec.PointerSize, spec.PointerSize);
    }

    sealed record Ty(string Name, string Kind, int Size, int Align, string Rust);

    sealed class Types : ISignatureTypeProvider<Ty, object>
    {
        public readonly MetadataReader Reader;
        public readonly ArchSpec Arch;
        readonly Dictionary<string, TypeDefinitionHandle> definitions = new();
        readonly Dictionary<string, Ty> values = new();
        readonly HashSet<string> active = new();
        public Types(MetadataReader reader, ArchSpec arch)
        {
            Reader = reader;
            Arch = arch;
            foreach (var h in reader.TypeDefinitions)
            {
                var d = reader.GetTypeDefinition(h);
                if (SupportsArch(reader, d.GetCustomAttributes(), arch))
                    definitions[FullName(reader, h)] = h;
            }
        }
        public TypeDefinitionHandle Find(string name) => definitions.Values.FirstOrDefault(h => Reader.GetString(Reader.GetTypeDefinition(h).Name) == name) is var h && !h.IsNil ? h : throw new InvalidDataException("type missing: " + name);
        public IEnumerable<TypeDefinitionHandle> Definitions => definitions.Values;
        public Ty GetPrimitiveType(PrimitiveTypeCode code) => code switch
        {
            PrimitiveTypeCode.Void => new("void", "void", 0, 1, "()"),
            PrimitiveTypeCode.Boolean => new("bool", "u32", 1, 1, "u8"),
            PrimitiveTypeCode.Byte => new("u8", "u32", 1, 1, "u8"),
            PrimitiveTypeCode.SByte => new("i8", "i32", 1, 1, "i8"),
            PrimitiveTypeCode.Char or PrimitiveTypeCode.UInt16 => new("u16", "u32", 2, 2, "u16"),
            PrimitiveTypeCode.Int16 => new("i16", "i32", 2, 2, "i16"),
            PrimitiveTypeCode.UInt32 => new("u32", "u32", 4, 4, "u32"),
            PrimitiveTypeCode.Int32 => new("i32", "i32", 4, 4, "i32"),
            PrimitiveTypeCode.UInt64 => new("u64", "u64", 8, 8, "u64"),
            PrimitiveTypeCode.Int64 => new("i64", "i64", 8, 8, "i64"),
            PrimitiveTypeCode.Single => new("f32", "f32", 4, 4, "f32"),
            PrimitiveTypeCode.Double => new("f64", "f64", 8, 8, "f64"),
            PrimitiveTypeCode.IntPtr => new("isize", Arch.SignedPtrKind, Arch.PointerSize, Arch.PointerAlign, Arch.SignedPtrRust),
            PrimitiveTypeCode.UIntPtr => new("usize", Arch.UnsignedPtrKind, Arch.PointerSize, Arch.PointerAlign, Arch.UnsignedPtrRust),
            _ => new(code.ToString(), "unsupported", 0, 1, ""),
        };
        public Ty GetPointerType(Ty element) => new(element.Name + "*", "ptr", Arch.PointerSize, Arch.PointerAlign, Arch.UnsignedPtrRust);
        public Ty GetByReferenceType(Ty element) => GetPointerType(element);
        public Ty GetSZArrayType(Ty element) => new(element.Name + "[]", "unsupported", 0, 1, "");
        public Ty GetArrayType(Ty element, ArrayShape shape)
        {
            if (shape.Rank != 1 || shape.Sizes.Length != 1) return GetSZArrayType(element);
            return new(element.Name + "[" + shape.Sizes[0] + "]", "aggregate", element.Size * shape.Sizes[0], element.Align, "[" + element.Rust + "; " + shape.Sizes[0] + "]");
        }
        public Ty GetFunctionPointerType(MethodSignature<Ty> signature) => new("fn*", "ptr", Arch.PointerSize, Arch.PointerAlign, Arch.UnsignedPtrRust);
        public Ty GetGenericInstantiation(Ty generic, ImmutableArray<Ty> args) => new(generic.Name, "unsupported", 0, 1, "");
        public Ty GetGenericMethodParameter(object context, int index) => new("!!" + index, "unsupported", 0, 1, "");
        public Ty GetGenericTypeParameter(object context, int index) => new("!" + index, "unsupported", 0, 1, "");
        public Ty GetModifiedType(Ty modifier, Ty value, bool required) => value;
        public Ty GetPinnedType(Ty value) => value;
        public Ty GetTypeFromSpecification(MetadataReader reader, object context, TypeSpecificationHandle handle, byte kind) => reader.GetTypeSpecification(handle).DecodeSignature(this, context);
        public Ty GetTypeFromDefinition(MetadataReader reader, TypeDefinitionHandle handle, byte kind) => Named(FullName(reader, handle), kind);
        public Ty GetTypeFromReference(MetadataReader reader, TypeReferenceHandle handle, byte kind) => Named(FullName(reader, handle), kind);
        public Ty Entity(EntityHandle h) => h.Kind switch
        {
            HandleKind.TypeDefinition => GetTypeFromDefinition(Reader, (TypeDefinitionHandle)h, 0x12),
            HandleKind.TypeReference => GetTypeFromReference(Reader, (TypeReferenceHandle)h, 0x12),
            _ => new("unknown", "unsupported", 0, 1, ""),
        };
        Ty Named(string name, byte kind)
        {
            if (values.TryGetValue(name, out var cached)) return cached;
            // WinMD references this CLR primitive instead of defining GUID.
            // Four opaque DWORDs preserve its 16 bytes and native 4-byte alignment
            // on both x86 and amd64 (LLP64); callers interpret identifier bytes,
            // never CLR object fields.
            if (name == "System.Guid") return new(name, "aggregate", 16, 4, "[u32; 4]");
            if (!definitions.TryGetValue(name, out var h))
                return new(name, "unsupported", 0, 1, "");
            var d = Reader.GetTypeDefinition(h);
            string shortName = Reader.GetString(d.Name);
            if ((d.Attributes & TypeAttributes.Interface) != 0 || kind == 0x12 && BaseName(d) != "System.ValueType" && BaseName(d) != "System.Enum")
                return new(name, "ptr", Arch.PointerSize, Arch.PointerAlign, Arch.UnsignedPtrRust);
            if (!active.Add(name)) return new(name, "unsupported", 0, 1, "");
            var fields = d.GetFields().Select(f => Reader.GetFieldDefinition(f)).Where(f => (f.Attributes & FieldAttributes.Static) == 0).ToArray();
            Ty result;
            if (BaseName(d) == "System.Enum" || HasAttribute(Reader, d.GetCustomAttributes(), "NativeTypedefAttribute"))
            {
                var inner = fields.Single().DecodeSignature(this, null);
                var abiKind = inner.Kind;
                if (shortName == "PCSTR" || shortName == "PSTR") abiKind = "str8";
                if (shortName == "PCWSTR" || shortName == "PWSTR") abiKind = "str16";
                bool pointerSizedHandle = inner.Kind == "ptr"
                    || (Arch.Arch == TargetArch.Amd64 && inner.Name is "isize" or "usize");
                if (shortName.StartsWith("H") && pointerSizedHandle && shortName != "HRESULT") abiKind = "handle";
                result = inner with { Name = name, Kind = abiKind };
            }
            else
            {
                int size = 0, align = 1;
                var layout = d.GetLayout();
                int pack = layout.PackingSize == 0 ? Arch.DefaultPacking : layout.PackingSize;
                foreach (var f in fields)
                {
                    var t = f.DecodeSignature(this, null);
                    if (t.Kind == "unsupported") { size = 0; break; }
                    int fa = Math.Min(pack, t.Align);
                    align = Math.Max(align, fa);
                    int offset = f.GetOffset();
                    if (offset < 0) offset = Round(size, fa);
                    size = Math.Max(size, offset + t.Size);
                }
                size = Math.Max(Round(size, align), layout.Size);
                result = new(name, size == 0 ? "unsupported" : "aggregate", size, align, shortName);
            }
            active.Remove(name);
            values[name] = result;
            return result;
        }
        string BaseName(TypeDefinition d) => d.BaseType.IsNil ? "" : FullName(Reader, d.BaseType);
    }

    static int Round(int n, int align) => (n + align - 1) / align * align;

    static bool ByteArrayStorage(string type)
    {
        if (!type.StartsWith("u8[", StringComparison.Ordinal) || !type.EndsWith(']')) return false;
        string count = type.Substring(3, type.Length - 4);
        return count.Length != 0 && count.All(c => c >= '0' && c <= '9')
            && int.TryParse(count, out int size) && size > 0 && size <= 65536;
    }

    static string FullName(MetadataReader r, EntityHandle h)
    {
        if (h.IsNil) return "";
        if (h.Kind == HandleKind.TypeDefinition) {
            var t = r.GetTypeDefinition((TypeDefinitionHandle)h);
            var parent = t.GetDeclaringType();
            return parent.IsNil ? r.GetString(t.Namespace) + "." + r.GetString(t.Name) : FullName(r,parent) + "+" + r.GetString(t.Name);
        }
        if (h.Kind == HandleKind.TypeReference) {
            var t = r.GetTypeReference((TypeReferenceHandle)h);
            return t.ResolutionScope.Kind == HandleKind.TypeReference ? FullName(r,t.ResolutionScope) + "+" + r.GetString(t.Name) : r.GetString(t.Namespace) + "." + r.GetString(t.Name);
        }
        return "";
    }
    static string AttributeName(MetadataReader r, CustomAttributeHandle h)
    {
        var a = r.GetCustomAttribute(h);
        EntityHandle parent = a.Constructor.Kind == HandleKind.MemberReference
            ? r.GetMemberReference((MemberReferenceHandle)a.Constructor).Parent
            : r.GetMethodDefinition((MethodDefinitionHandle)a.Constructor).GetDeclaringType();
        return FullName(r, parent).Split('.').Last();
    }
    static bool HasAttribute(MetadataReader r, CustomAttributeHandleCollection attrs, string name) => attrs.Any(a => AttributeName(r, a) == name);
    static bool SupportsArch(MetadataReader r, CustomAttributeHandleCollection attrs, ArchSpec arch)
    {
        foreach (var a in attrs)
            if (AttributeName(r, a) == "SupportedArchitectureAttribute")
            {
                var blob = r.GetBlobReader(r.GetCustomAttribute(a).Value);
                if (blob.ReadUInt16() != 1) throw new InvalidDataException("attribute prologue");
                return (blob.ReadInt32() & arch.SupportedArchMask) != 0;
            }
        return true;
    }
    public static string[] SupportedPlatforms(string winmd) => SupportedPlatforms(winmd, "x86");
    public static string[] SupportedPlatforms(string winmd, string arch)
    {
        var spec = ArchSpec.FromName(arch);
        using var stream = File.OpenRead(winmd);
        using var pe = new PEReader(stream);
        var reader = pe.GetMetadataReader();
        var rows = new SortedSet<string>(StringComparer.Ordinal);
        foreach (var handle in reader.MethodDefinitions)
        {
            var method = reader.GetMethodDefinition(handle);
            if ((method.Attributes & MethodAttributes.PinvokeImpl) == 0
                || !SupportsArch(reader, method.GetCustomAttributes(), spec)) continue;
            var import = method.GetImport();
            string module = reader.GetString(reader.GetModuleReference(import.Module).Name).ToLowerInvariant();
            if (!module.EndsWith(".dll") && !module.EndsWith(".drv")) module += ".dll";
            string minimum = "";
            foreach (var attribute in method.GetCustomAttributes())
            {
                if (AttributeName(reader, attribute) != "SupportedOSPlatformAttribute") continue;
                var value = reader.GetBlobReader(reader.GetCustomAttribute(attribute).Value);
                if (value.ReadUInt16() != 1) throw new InvalidDataException("platform attribute prologue");
                minimum = value.ReadSerializedString() ?? "";
            }
            rows.Add(module + "\t" + reader.GetString(import.Name) + "\t" + minimum);
        }
        return rows.ToArray();
    }
    static string Parameters(MetadataReader r, MethodDefinition m, MethodSignature<Ty> sig, ArchSpec arch)
    {
        var names = m.GetParameters().Select(p => r.GetParameter(p)).Where(p => p.SequenceNumber > 0).ToDictionary(p => p.SequenceNumber, p => r.GetString(p.Name));
        return string.Join("|", sig.ParameterTypes.Select((t, i) => names.GetValueOrDefault(i + 1, "arg" + i) + ":" + t.Name + ":" + t.Kind + ":" + arch.ParameterSlots(t)));
    }

    // DXGI display objects, D3D10.1 and D3D11.2.
    static readonly string[] GraphicsInterfaces = (
        "IDXGIObject IDXGIDeviceSubObject IDXGIResource IDXGIResource1 IDXGIKeyedMutex " +
        "IDXGIFactory IDXGIFactory1 IDXGIFactory2 IDXGIFactory3 IDXGIFactory4 IDXGIFactory5 IDXGIFactory6 IDXGIFactory7 " +
        "IDXGIAdapter IDXGIAdapter1 IDXGIAdapter2 IDXGIAdapter3 IDXGIAdapter4 " +
        "IDXGIOutput IDXGIOutput1 IDXGIOutput2 IDXGIOutput3 IDXGIOutput4 IDXGIOutput5 IDXGIOutput6 " +
        "IDXGIOutputDuplication IDXGISwapChain IDXGISwapChain1 IDXGISwapChain2 " +
        "IDXGISurface IDXGISurface1 IDXGISurface2 IDXGIDevice IDXGIDevice1 IDXGIDevice2 IDXGIDevice3 IDXGIDevice4 " +
        "ID3D10Device ID3D10Device1 ID3D10DeviceChild ID3D10Resource ID3D10Buffer ID3D10Texture1D " +
        "ID3D10Texture2D ID3D10Texture3D ID3D10View ID3D10ShaderResourceView ID3D10ShaderResourceView1 " +
        "ID3D10RenderTargetView ID3D10DepthStencilView ID3D10VertexShader ID3D10GeometryShader ID3D10PixelShader " +
        "ID3D10InputLayout ID3D10SamplerState ID3D10DepthStencilState ID3D10BlendState ID3D10BlendState1 " +
        "ID3D10RasterizerState ID3D10Asynchronous ID3D10Query ID3D10Predicate ID3D10Counter ID3D10Multithread " +
        "ID3D11Device ID3D11Device1 ID3D11Device2 ID3D11DeviceContext ID3D11DeviceContext1 ID3D11DeviceContext2 ID3D11DeviceChild " +
        "ID3D11Resource ID3D11Buffer ID3D11Texture1D ID3D11Texture2D ID3D11Texture3D ID3D11View " +
        "ID3D11ShaderResourceView ID3D11RenderTargetView ID3D11DepthStencilView ID3D11UnorderedAccessView " +
        "ID3D11VertexShader ID3D11HullShader ID3D11DomainShader ID3D11GeometryShader ID3D11PixelShader " +
        "ID3D11ComputeShader ID3D11InputLayout ID3D11SamplerState ID3D11DepthStencilState " +
        "ID3D11BlendState ID3D11BlendState1 ID3D11RasterizerState ID3D11RasterizerState1 " +
        "ID3D11Asynchronous ID3D11Query ID3D11Predicate ID3D11Counter ID3D11ClassInstance " +
        "ID3D11ClassLinkage ID3D11CommandList ID3DDeviceContextState ID3D11Multithread").Split(' ');

    static readonly string[] GraphicsRecords = (
        "D3DCOLORVALUE D3DRECT D3DVECTOR D3DMATRIX D3DHVERTEX D3DTLVERTEX D3DLVERTEX D3DVERTEX " +
        "D3DVIEWPORT D3DVIEWPORT2 D3DVIEWPORT7 D3DTRANSFORMDATA D3DLIGHTINGELEMENT D3DMATERIAL D3DMATERIAL7 " +
        "D3DLIGHT D3DLIGHT2 D3DLIGHT7 D3DLIGHTDATA D3DINSTRUCTION D3DEXECUTEBUFFERDESC D3DEXECUTEDATA " +
        "D3DTEXTURELOAD D3DPICKRECORD D3DSTATE D3DMATRIXLOAD D3DMATRIXMULTIPLY D3DPROCESSVERTICES " +
        "D3DTRIANGLE D3DLINE D3DSPAN D3DPOINT D3DBRANCH D3DSTATUS D3DCLIPSTATUS D3DSTATS " +
        "D3DVERTEXBUFFERDESC D3DDP_PTRSTRIDE D3DDRAWPRIMITIVESTRIDEDDATA D3DTRANSFORMCAPS D3DLIGHTINGCAPS " +
        "D3DPRIMCAPS D3DDEVICEDESC D3DDEVICEDESC7 D3DFINDDEVICESEARCH D3DFINDDEVICERESULT DDPIXELFORMAT " +
        "D3D11_DRAW_INSTANCED_INDIRECT_ARGS D3D11_DRAW_INDEXED_INSTANCED_INDIRECT_ARGS").Split(' ');

    // The records passed through void pointers and view unions do not appear directly in COM signatures.
    static bool GraphicsPayload(string name) =>
        (name.StartsWith("D3D11_FEATURE_DATA_", StringComparison.Ordinal)
            && name is not ("D3D11_FEATURE_DATA_D3D11_OPTIONS6" or "D3D11_FEATURE_DATA_VIDEO_DECODER_HISTOGRAM"))
        || name.StartsWith("D3D10_QUERY_DATA_", StringComparison.Ordinal)
        || name.StartsWith("D3D11_QUERY_DATA_", StringComparison.Ordinal);

    static void WriteTsv(string output, string file, IEnumerable<string> rows) =>
        File.WriteAllText(Path.Combine(output, file), string.Join("\n", rows) + "\n", new UTF8Encoding(false));

    static string GraphicsScope(string name) => name.StartsWith("Windows.Win32.Graphics.", StringComparison.Ordinal)
        ? name.Substring("Windows.Win32.Graphics.".Length).Split('.')[0] : "";

    public static void Generate(string winmd, string output, string modulesFile, string supplement, string selectedExports)
        => Generate(winmd, output, modulesFile, supplement, selectedExports, null, null, ArchSpec.X86);

    public static void Generate(string winmd, string output, string modulesFile, string supplement, string selectedExports, string sdkSupplement)
        => Generate(winmd, output, modulesFile, supplement, selectedExports, sdkSupplement, null, ArchSpec.X86);

    public static void Generate(string winmd, string output, string modulesFile, string supplement, string selectedExports, string sdkSupplement, string layoutProbe)
        => Generate(winmd, output, modulesFile, supplement, selectedExports, sdkSupplement, layoutProbe, ArchSpec.X86);

    public static void Generate(string winmd, string output, string modulesFile, string supplement, string selectedExports, string sdkSupplement, string layoutProbe, string arch)
        => Generate(winmd, output, modulesFile, supplement, selectedExports, sdkSupplement, layoutProbe, ArchSpec.FromName(arch));

    public static void Generate(string winmd, string output, string modulesFile, string supplement, string selectedExports, string sdkSupplement, string layoutProbe, TargetArch arch)
        => Generate(winmd, output, modulesFile, supplement, selectedExports, sdkSupplement, layoutProbe, ArchSpec.FromEnum(arch));

    static void Generate(string winmd, string output, string modulesFile, string supplement, string selectedExports, string sdkSupplement, string layoutProbe, ArchSpec arch)
    {
        using var stream = File.OpenRead(winmd);
        using var pe = new PEReader(stream);
        var r = pe.GetMetadataReader();
        var types = new Types(r, arch);
        var modules = File.ReadAllLines(modulesFile).Where(s => s.Length > 0 && !s.StartsWith("#")).ToHashSet(StringComparer.OrdinalIgnoreCase);
        var selected = string.IsNullOrEmpty(selectedExports)
            ? Array.Empty<(string Destination, string Source, int Words)>()
            : File.ReadLines(selectedExports).Where(line => line.Length != 0 && !line.StartsWith('#')).Select(line =>
            {
                var f = line.Split('\t');
                if (f.Length != 5 || f.Take(4).Any(s => s.Length == 0) || !int.TryParse(f[4], out int words) || words < 0 || words > 255)
                    throw new InvalidDataException("Invalid selected " + arch.Name + " export: " + line);
                return (Destination: f[0] + "\t" + f[1], Source: f[2] + "\t" + f[3], Words: words);
            }).ToArray();
        if (selected.Select(s => s.Destination).Distinct(StringComparer.Ordinal).Count() != selected.Length)
            throw new InvalidDataException("Duplicate selected " + arch.Name + " export destination");
        var selectedSources = selected.Select(s => s.Source).ToHashSet(StringComparer.Ordinal);
        var rows = new SortedDictionary<string, string>(StringComparer.Ordinal);
        var referenced = new HashSet<string>();
        foreach (var h in r.MethodDefinitions)
        {
            var m = r.GetMethodDefinition(h);
            if ((m.Attributes & MethodAttributes.PinvokeImpl) == 0 || !SupportsArch(r, m.GetCustomAttributes(), arch)) continue;
            var import = m.GetImport();
            string module = r.GetString(r.GetModuleReference(import.Module).Name).ToLowerInvariant();
            if (!module.EndsWith(".dll") && !module.EndsWith(".drv")) module += ".dll";
            string name = r.GetString(import.Name);
            if (!modules.Contains(module) && !selectedSources.Contains(module + "\t" + name)) continue;
            var sig = m.DecodeSignature(types, null);
            referenced.Add(sig.ReturnType.Name);
            foreach (var parameter in sig.ParameterTypes) referenced.Add(parameter.Name);
            string conv;
            if (arch.Arch == TargetArch.Amd64)
            {
                conv = sig.Header.CallingConvention == SignatureCallingConvention.VarArgs
                    ? "variadic"
                    : (import.Attributes & MethodImportAttributes.CallingConventionMask) switch
                    {
                        MethodImportAttributes.CallingConventionCDecl
                            or MethodImportAttributes.CallingConventionStdCall
                            or MethodImportAttributes.CallingConventionWinApi => "win64",
                        _ => "unsupported",
                    };
            }
            else
            {
                conv = (import.Attributes & MethodImportAttributes.CallingConventionMask) switch
                {
                    MethodImportAttributes.CallingConventionCDecl => "cdecl",
                    MethodImportAttributes.CallingConventionStdCall or MethodImportAttributes.CallingConventionWinApi => "stdcall",
                    _ => "unsupported",
                };
                if (sig.Header.CallingConvention == SignatureCallingConvention.VarArgs) conv = "variadic";
            }
            string row = module + "\t" + name + "\t" + conv + "\t" + sig.ReturnType.Kind + "\t" + sig.ReturnType.Name + "\t" + Parameters(r, m, sig, arch);
            string key = module + "\t" + name;
            if (rows.TryGetValue(key, out var prior) && prior != row) throw new InvalidDataException("Conflicting " + arch.Name + " signature: " + key);
            rows[key] = row;
        }
        string expectedSelectedConv = arch.Arch == TargetArch.Amd64 ? "win64" : "stdcall";
        foreach (var selection in selected)
        {
            if (!rows.TryGetValue(selection.Source, out var source))
                throw new InvalidDataException("Selected " + arch.Name + " export missing from pinned WinMD: " + selection.Source);
            var f = source.Split('\t');
            int words = f[5].Split('|', StringSplitOptions.RemoveEmptyEntries).Sum(parameter => int.Parse(parameter.Split(':').Last()));
            if (f[2] != expectedSelectedConv || (arch.Arch == TargetArch.X86 && words != selection.Words))
                throw new InvalidDataException("Selected " + arch.Name + " export stack contract changed: " + selection.Source);
            // Aliases inherit the complete source declaration; no parameter or
            // return-type declaration is copied into the selection input.
            string row = selection.Destination + "\t" + string.Join("\t", f.Skip(2));
            if (rows.TryGetValue(selection.Destination, out var prior) && prior != row)
                throw new InvalidDataException("Conflicting selected " + arch.Name + " export: " + selection.Destination);
            rows[selection.Destination] = row;
        }
        Directory.CreateDirectory(output);
        if (arch.Arch == TargetArch.X86 && !string.IsNullOrEmpty(supplement))
        foreach (var row in File.ReadLines(supplement).Where(line => line.Length != 0 && !line.StartsWith('#')))
        {
            var f = row.Split('\t');
            // process.h/corecrt_wprocess.h list forms have a mandatory pathname
            // and arg0, preceded by mode for spawn. Do not project ellipsis as
            // fixed arguments or infer a stack contract from the export name.
            bool crtProcessName = f.Length == 6
                && System.Text.RegularExpressions.Regex.IsMatch(f[1], "^_w?(exec|spawn)l(p?e?)$");
            bool crtProcessList = crtProcessName && f[2] == "variadic" && f[3] == "i32" && f[4] == "intptr_t";
            if (crtProcessName && !crtProcessList)
                throw new InvalidDataException("CRT process list stack contract changed: " + row);
            if (crtProcessList)
            {
                bool wide = f[1].StartsWith("_w"), spawn = f[1].Contains("spawn");
                string character = wide ? "wchar_t" : "char", kind = wide ? "str16" : "str8";
                string prefix = spawn ? "mode:int:i32:1|" : "";
                if (f[5] != prefix + "path:const " + character + "*:" + kind + ":1|arg0:const " + character + "*:" + kind + ":1")
                    throw new InvalidDataException("CRT process list stack contract changed: " + row);
            }
            bool crtSetjmpName = f.Length == 6 && f[1] == "_setjmp3";
            bool crtSetjmp = crtSetjmpName && f[2] == "variadic" && f[3] == "i32" && f[4] == "int"
                && f[5] == "buffer:jmp_buf:ptr:1|count:int:i32:1";
            if (crtSetjmpName && !crtSetjmp)
                throw new InvalidDataException("CRT setjmp stack contract changed: " + row);
            bool crtJumpName = f.Length == 6 && f[1] == "__CxxLongjmpUnwind";
            bool crtJump = crtJumpName && f[2] == "stdcall" && f[3] == "void" && f[4] == "void"
                && f[5] == "buffer:_JUMP_BUFFER*:ptr:1";
            if (crtJumpName && !crtJump)
                throw new InvalidDataException("CRT C++ local unwind callback stack contract changed: " + row);
            bool crtThrowName = f.Length == 6 && f[1] == "_CxxThrowException";
            bool crtThrow = crtThrowName && f[2] == "stdcall" && f[3] == "void" && f[4] == "void"
                && f[5] == "object:void*:ptr:1|info:_ThrowInfo*:ptr:1";
            if (crtThrowName && !crtThrow)
                throw new InvalidDataException("CRT C++ throw stack contract changed: " + row);
            bool crtVariadic = f.Length == 6 && new[] { "msvcr80.dll", "msvcr90.dll" }.Contains(f[0])
                && new[] { "sprintf_s", "_snprintf_s", "swprintf_s", "_snwprintf_s", "_scprintf", "_scwprintf" }.Contains(f[1])
                && f[2] == "variadic" && f[3] == "i32" && f[4] == "int";
            bool crtSprintf = f.Length == 6 && new[] { "msvcrt.dll", "msvcr80.dll", "msvcr90.dll" }.Contains(f[0])
                && f[1] == "sprintf" && f[2] == "variadic" && f[3] == "i32" && f[4] == "int"
                && f[5] == "buffer:char*:str8:1|format:const char*:str8:1";
            bool crtStrtod = f.Length == 6 && new[] { "msvcrt.dll", "msvcr80.dll", "msvcr90.dll" }.Contains(f[0])
                && f[1] == "strtod" && f[2] == "cdecl" && f[3] == "f64" && f[4] == "double"
                && f[5] == "text:const char*:str8:1|end:char**:ptr:1";
            bool crtDifftime = f.Length == 6 && new[] { "msvcrt.dll", "msvcr80.dll", "msvcr90.dll" }.Contains(f[0])
                && f[1] == "_difftime64" && f[2] == "cdecl" && f[3] == "f64" && f[4] == "double"
                && f[5] == "end:__time64_t:u64:2|begin:__time64_t:u64:2";
            bool crtRound = f.Length == 6 && new[] { "msvcrt.dll", "msvcr80.dll", "msvcr90.dll" }.Contains(f[0])
                && new[] { "floor", "ceil", "fabs" }.Contains(f[1]) && f[2] == "cdecl"
                && f[3] == "f64" && f[4] == "double" && f[5] == "value:double:f64:2";
            if (f.Length == 6 && new[] { "msvcrt.dll", "msvcr80.dll", "msvcr90.dll" }.Contains(f[0])
                && new[] { "_CIpow", "_CIlog10", "_CIlog" }.Contains(f[1])
                && (f[2] != "cdecl" || f[3] != "void" || f[4] != "void" || f[5].Length != 0))
                throw new InvalidDataException("CRT register-stack x87 intrinsic contract changed: " + row);
            if (f.Length == 6 && new[] { "msvcrt.dll", "msvcr80.dll", "msvcr90.dll" }.Contains(f[0])
                && f[1] == "qsort"
                && (f[2] != "cdecl" || f[3] != "void" || f[4] != "void"
                    || f[5] != "base:void*:ptr:1|number:size_t:u32:1|width:size_t:u32:1|compare:fn*:ptr:1"))
                throw new InvalidDataException("CRT guest comparator sort stack contract changed: " + row);
            if (f.Length == 6 && new[] { "msvcrt.dll", "msvcr80.dll", "msvcr90.dll" }.Contains(f[0])
                && new[] { "fputc", "putc" }.Contains(f[1])
                && (f[2] != "cdecl" || f[3] != "i32" || f[4] != "int"
                    || f[5] != "character:int:i32:1|stream:FILE*:ptr:1"))
                throw new InvalidDataException("CRT byte stream output stack contract changed: " + row);
            if (f.Length == 6 && new[] { "msvcrt.dll", "msvcr80.dll", "msvcr90.dll" }.Contains(f[0])
                && new[] { "strpbrk", "strcspn", "strspn" }.Contains(f[1]))
            {
                bool pointer = f[1] == "strpbrk";
                if (f[2] != "cdecl" || f[3] != (pointer ? "ptr" : "u32")
                    || f[4] != (pointer ? "char*" : "size_t")
                    || f[5] != "text:const char*:str8:1|set:const char*:str8:1")
                    throw new InvalidDataException("CRT byte-set scan stack contract changed: " + row);
            }
            bool crtModf = f.Length == 6 && new[] { "msvcrt.dll", "msvcr80.dll", "msvcr90.dll" }.Contains(f[0])
                && f[1] == "modf" && f[2] == "cdecl" && f[3] == "f64" && f[4] == "double"
                && f[5] == "value:double:f64:2|integer:double*:ptr:1";
            bool crtLdexp = f.Length == 6 && new[] { "msvcrt.dll", "msvcr80.dll", "msvcr90.dll" }.Contains(f[0])
                && f[1] == "ldexp" && f[2] == "cdecl" && f[3] == "f64" && f[4] == "double"
                && f[5] == "value:double:f64:2|exponent:int:i32:1";
            bool crtBinaryMath = f.Length == 6 && new[] { "msvcrt.dll", "msvcr80.dll", "msvcr90.dll" }.Contains(f[0])
                && new[] { "pow", "_hypot" }.Contains(f[1]) && f[2] == "cdecl"
                && f[3] == "f64" && f[4] == "double" && f[5] == "x:double:f64:2|y:double:f64:2";
            if (f.Length == 6 && new[] { "msvcrt.dll", "msvcr80.dll", "msvcr90.dll" }.Contains(f[0])
                && new[] { "pow", "_hypot" }.Contains(f[1]) && !crtBinaryMath)
                throw new InvalidDataException("CRT binary math stack contract changed: " + row);
            if (f.Length == 6 && new[] { "msvcrt.dll", "msvcr80.dll", "msvcr90.dll" }.Contains(f[0])
                && f[1] == "ldexp" && !crtLdexp)
                throw new InvalidDataException("CRT binary64 scaling stack contract changed: " + row);
            if (f.Length == 6 && new[] { "msvcrt.dll", "msvcr80.dll", "msvcr90.dll" }.Contains(f[0])
                && f[1] == "modf" && !crtModf)
                throw new InvalidDataException("CRT fractional split stack contract changed: " + row);
            if (f.Length == 6 && new[] { "msvcrt.dll", "msvcr80.dll", "msvcr90.dll" }.Contains(f[0])
                && new[] { "_beginthreadex", "_endthreadex" }.Contains(f[1]))
            {
                bool begin = f[1] == "_beginthreadex";
                string parameters = begin
                    ? "security:void*:ptr:1|stackSize:unsigned int:u32:1|startAddress:_beginthreadex_proc_type:ptr:1|argument:void*:ptr:1|initFlag:unsigned int:u32:1|threadId:unsigned int*:ptr:1"
                    : "returnCode:unsigned int:u32:1";
                if (f[2] != "cdecl" || f[3] != (begin ? "u32" : "void")
                    || f[4] != (begin ? "uintptr_t" : "void") || f[5] != parameters)
                    throw new InvalidDataException("CRT extended thread stack contract changed: " + row);
            }
            bool crtIntegerName = f.Length == 6 && new[] {
                "atoi", "atol", "atoll", "_atoi64", "_wtoi", "_wtol", "_wtoll", "_wtoi64",
                "strtol", "strtoul", "strtoll", "strtoull", "_strtoi64", "_strtoui64",
                "wcstol", "wcstoul", "wcstoll", "wcstoull", "_wcstoi64", "_wcstoui64"
            }.Contains(f[1]);
            bool crtInteger = false;
            if (crtIntegerName)
            {
                bool wide = f[1].StartsWith("_w") || f[1].StartsWith("wcs");
                bool signed = !f[1].Contains('u');
                bool bits64 = f[1].Contains("64") || f[1].EndsWith("ll");
                bool decimalOnly = new[] { "atoi", "atol", "atoll", "_atoi64", "_wtoi", "_wtol", "_wtoll", "_wtoi64" }.Contains(f[1]);
                string unit = wide ? "wchar_t" : "char";
                string parameters = "text:const " + unit + "*:str" + (wide ? "16" : "8") + ":1";
                if (!decimalOnly) parameters += "|end:" + unit + "**:ptr:1|base:int:i32:1";
                string resultKind = (signed ? "i" : "u") + (bits64 ? "64" : "32");
                string resultType = bits64 ? (f[1].Contains("64") ? "__int64" : "long long")
                    : (f[1] == "atoi" || f[1] == "_wtoi" ? "int" : "long");
                if (!signed) resultType = "unsigned " + resultType;
                crtInteger = f[2] == "cdecl" && f[3] == resultKind && f[4] == resultType && f[5] == parameters;
                if (!crtInteger) throw new InvalidDataException("CRT integer conversion stack contract changed: " + row);
            }
            string[] integerOutputNames = { "_itoa", "_ltoa", "_ultoa", "_i64toa", "_ui64toa", "_itow", "_ltow", "_ultow", "_i64tow", "_ui64tow" };
            bool crtIntegerOutputName = f.Length == 6 && integerOutputNames.Any(name => f[1] == name || f[1] == name + "_s");
            bool crtIntegerOutput = false;
            if (crtIntegerOutputName)
            {
                bool bits64 = f[1].Contains("64"), wide = f[1].Contains('w'), secure = f[1].EndsWith("_s");
                bool signed = !f[1].StartsWith("_u");
                string type = bits64 ? "__int64" : (f[1].StartsWith("_itoa") || f[1].StartsWith("_itow") ? "int" : "long");
                if (!signed) type = "unsigned " + type;
                string kind = (signed ? "i" : "u") + (bits64 ? "64" : "32");
                string unit = wide ? "wchar_t" : "char";
                string parameters = "value:" + type + ":" + kind + ":" + (bits64 ? "2" : "1") + "|buffer:" + unit + "*:ptr:1";
                if (secure) parameters += "|capacity:size_t:u32:1";
                parameters += "|radix:int:i32:1";
                crtIntegerOutput = f[2] == "cdecl" && f[3] == (secure ? "i32" : "ptr")
                    && f[4] == (secure ? "errno_t" : unit + "*") && f[5] == parameters;
                if (!crtIntegerOutput) throw new InvalidDataException("CRT integer formatting stack contract changed: " + row);
            }
            string makeTimeName = f.Length == 6 && f[1].StartsWith("_o_") ? f[1][3..] : (f.Length == 6 ? f[1] : "");
            bool crtMakeTimeName = new[] { "mktime", "_mktime32", "_mktime64", "_mkgmtime", "_mkgmtime32", "_mkgmtime64" }.Contains(makeTimeName);
            bool crtMakeTime = false;
            if (crtMakeTimeName)
            {
                bool wide = makeTimeName.EndsWith("64");
                crtMakeTime = f[2] == "cdecl" && f[3] == (wide ? "i64" : "i32")
                    && f[4] == (wide ? "__time64_t" : "__time32_t") && f[5] == "time:struct tm*:ptr:1";
                if (!crtMakeTime) throw new InvalidDataException("CRT calendar stack contract changed: " + row);
            }
            bool crtDataArray = f.Length == 6 && f[2] == "data" && f[3] == "aggregate"
                && ByteArrayStorage(f[4]) && f[5].Length == 0;
            bool crtDataDouble = f.Length == 6 && f[2] == "data" && f[3] == "f64"
                && f[4] == "double" && f[5].Length == 0;
            if (f.Length != 6 || (!new[] { "cdecl", "data" }.Contains(f[2]) && !crtVariadic && !crtSprintf && !crtProcessList && !crtThrow && !crtSetjmp && !crtJump) || (!new[] { "u32", "i32", "u64", "void", "ptr" }.Contains(f[3]) && !crtMakeTime && !crtInteger && !crtDataDouble && !crtDataArray && !crtStrtod && !crtDifftime && !crtRound && !crtModf && !crtLdexp && !crtBinaryMath)
                || (f[2] == "data" && (f[3] == "void" || f[5].Length != 0)))
                throw new InvalidDataException("Invalid supplemental x86 signature: " + row);
            foreach (var parameter in f[5].Split('|', StringSplitOptions.RemoveEmptyEntries))
            {
                var p = parameter.Split(':');
                bool crtTime64Parameter = crtDifftime && p.Length == 4
                    && p[1] == "__time64_t" && p[2] == "u64" && p[3] == "2";
                bool crtRoundParameter = (crtRound || crtModf || crtLdexp || crtBinaryMath) && p.Length == 4
                    && p[1] == "double" && p[2] == "f64" && p[3] == "2";
                bool crtIntegerOutputParameter = crtIntegerOutput && p.Length == 4 && p[0] == "value"
                    && (p[2] == "u64" || p[2] == "i64") && p[3] == "2";
                if (p.Length != 4 || ((!new[] { "u32", "i32", "ptr", "str8", "str16" }.Contains(p[2]) || p[3] != "1") && !crtTime64Parameter && !crtRoundParameter && !crtIntegerOutputParameter))
                    throw new InvalidDataException("Invalid supplemental x86 parameter: " + parameter);
            }
            var key = f[0] + "\t" + f[1];
            if (rows.TryGetValue(key, out var prior) && prior != row)
                throw new InvalidDataException("Conflicting supplemental x86 signature: " + key);
            rows[key] = row;
        }
        // Explicit SDK declarations cover exports omitted by the pinned WinMD.
        // Keep their scope narrow and merge into the same runtime signature table.
        if (arch.Arch == TargetArch.X86 && !string.IsNullOrEmpty(sdkSupplement))
        foreach (var row in File.ReadLines(sdkSupplement).Where(line => line.Length != 0 && !line.StartsWith('#')))
        {
            var f = row.Split('\t');
            bool vcm = f.Length == 6 && f[0] == "msvfw32.dll" && new[] { "ICInstall", "ICRemove" }.Contains(f[1]) && f[3] == "i32";
            bool drawDibOpen = f.Length == 6 && f[0] == "msvfw32.dll" && f[1] == "DrawDibOpen"
                && f[3] == "handle" && f[4] == "Windows.Win32.Foundation.HANDLE" && f[5].Length == 0;
            bool drawDib = f.Length == 6 && f[0] == "msvfw32.dll" && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.BOOL"
                && ((f[1] == "DrawDibClose" && f[5] == "hdd:Windows.Win32.Foundation.HANDLE:handle:1")
                    || (f[1] == "DrawDibDraw" && f[5] == "hdd:Windows.Win32.Foundation.HANDLE:handle:1|hdc:Windows.Win32.Graphics.Gdi.HDC:handle:1|xDst:i32:i32:1|yDst:i32:i32:1|dxDst:i32:i32:1|dyDst:i32:i32:1|lpbi:Windows.Win32.Graphics.Gdi.BITMAPINFOHEADER*:ptr:1|lpBits:void*:ptr:1|xSrc:i32:i32:1|ySrc:i32:i32:1|dxSrc:i32:i32:1|dySrc:i32:i32:1|wFlags:u32:u32:1"));
            bool mciWnd = f.Length == 6 && f[0] == "msvfw32.dll" && f[2] == "cdecl"
                && (f[1] == "MCIWndRegisterClass" && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.BOOL" && f[5].Length == 0
                    || f[3] == "handle" && f[4] == "Windows.Win32.Foundation.HWND"
                    && (f[1] == "MCIWndCreateA" && f[5] == "hwndParent:Windows.Win32.Foundation.HWND:handle:1|hInstance:Windows.Win32.Foundation.HINSTANCE:handle:1|dwStyle:u32:u32:1|szFile:Windows.Win32.Foundation.PCSTR:str8:1"
                        || f[1] == "MCIWndCreateW" && f[5] == "hwndParent:Windows.Win32.Foundation.HWND:handle:1|hInstance:Windows.Win32.Foundation.HINSTANCE:handle:1|dwStyle:u32:u32:1|szFile:Windows.Win32.Foundation.PCWSTR:str16:1"));
            bool amErrorText = f.Length == 6 && f[0] == "quartz.dll" && f[1] == "AMGetErrorTextA"
                && f[3] == "u32" && f[4] == "u32"
                && f[5] == "hr:Windows.Win32.Foundation.HRESULT:i32:1|pbuffer:Windows.Win32.Foundation.PSTR:str8:1|MaxLen:u32:u32:1";
            bool d3dx = f.Length == 6 && (f[0] == "d3dx9_43.dll" || f[0] == "d3dx9_29.dll")
                && new[] { "D3DXMatrixMultiply", "D3DXMatrixTranspose", "D3DXMatrixScaling", "D3DXMatrixTranslation", "D3DXMatrixLookAtLH", "D3DXVec3Project", "D3DXMatrixRotationYawPitchRoll", "D3DXMatrixRotationY", "D3DXMatrixRotationX", "D3DXMatrixRotationZ", "D3DXMatrixPerspectiveFovLH", "D3DXVec4Transform", "D3DXVec3TransformCoord", "D3DXVec3Transform", "D3DXVec3CatmullRom", "D3DXVec2Transform", "D3DXVec2TransformCoord", "D3DXVec2TransformNormal", "D3DXMatrixTransformation2D" }.Contains(f[1])
                && f[3] == "ptr" && f[4] == (f[1] switch { "D3DXVec2TransformCoord" or "D3DXVec2TransformNormal" => "D3DXVECTOR2*", "D3DXVec3Project" or "D3DXVec3TransformCoord" or "D3DXVec3CatmullRom" => "D3DXVECTOR3*", "D3DXVec4Transform" or "D3DXVec3Transform" or "D3DXVec2Transform" => "D3DXVECTOR4*", _ => "D3DXMATRIX*" });
            bool d3dxScalars = d3dx && new[] { "D3DXMatrixScaling", "D3DXMatrixTranslation", "D3DXMatrixRotationYawPitchRoll", "D3DXMatrixRotationY", "D3DXMatrixRotationX", "D3DXMatrixRotationZ", "D3DXMatrixPerspectiveFovLH", "D3DXVec3CatmullRom", "D3DXMatrixTransformation2D" }.Contains(f[1]);
            bool d3dxEffect = f.Length == 6 && f[0] == "d3dx9_43.dll"
                && new[] { "D3DXCreateEffect", "D3DXGetShaderOutputSemantics" }.Contains(f[1])
                && f[3] == "i32" && f[4] == "HRESULT";
            bool d3dxStack = f.Length == 6 && f[0] == "d3dx9_43.dll" && f[1] == "D3DXCreateMatrixStack"
                && f[3] == "i32" && f[4] == "HRESULT"
                && f[5] == "Flags:DWORD:u32:1|ppStack:LPD3DXMATRIXSTACK*:ptr:1"
                || f.Length == 6 && f[0] == "d3dx9_43.dll" && f[1] == "D3DXCreateSprite"
                && f[3] == "i32" && f[4] == "HRESULT"
                && f[5] == "pDevice:LPDIRECT3DDEVICE9:ptr:1|ppSprite:LPD3DXSPRITE*:ptr:1";
            bool d3dxSave = f.Length == 6 && f[0] == "d3dx9_43.dll" && f[3] == "i32" && f[4] == "HRESULT"
                && (f[1] == "D3DXSaveSurfaceToFileInMemory"
                    && f[5] == "ppDestBuf:LPD3DXBUFFER*:ptr:1|DestFormat:D3DXIMAGE_FILEFORMAT:i32:1|pSrcSurface:LPDIRECT3DSURFACE9:ptr:1|pSrcPalette:const PALETTEENTRY*:ptr:1|pSrcRect:const RECT*:ptr:1"
                    || f[1] == "D3DXSaveSurfaceToFileW"
                    && f[5] == "pDestFile:LPCWSTR:str16:1|DestFormat:D3DXIMAGE_FILEFORMAT:i32:1|pSrcSurface:LPDIRECT3DSURFACE9:ptr:1|pSrcPalette:const PALETTEENTRY*:ptr:1|pSrcRect:const RECT*:ptr:1");
            bool d3dxTexture = f.Length == 6 && f[0] == "d3dx9_43.dll" && f[3] == "i32" && f[4] == "HRESULT"
                && (f[1] == "D3DXCreateTextureFromFileInMemoryEx"
                    && f[5] == "pDevice:LPDIRECT3DDEVICE9:ptr:1|pSrcData:LPCVOID:ptr:1|SrcDataSize:UINT:u32:1|Width:UINT:u32:1|Height:UINT:u32:1|MipLevels:UINT:u32:1|Usage:DWORD:u32:1|Format:D3DFORMAT:i32:1|Pool:D3DPOOL:i32:1|Filter:DWORD:u32:1|MipFilter:DWORD:u32:1|ColorKey:D3DCOLOR:u32:1|pSrcInfo:D3DXIMAGE_INFO*:ptr:1|pPalette:PALETTEENTRY*:ptr:1|ppTexture:LPDIRECT3DTEXTURE9*:ptr:1"
                    || f[1] == "D3DXGetImageInfoFromFileInMemory"
                    && f[5] == "pSrcData:LPCVOID:ptr:1|SrcDataSize:UINT:u32:1|pSrcInfo:D3DXIMAGE_INFO*:ptr:1");
            bool d3dxTextureCreate = f.Length == 6 && (f[0] == "d3dx9_43.dll" || f[0] == "d3dx9_29.dll") && f[3] == "i32" && f[4] == "HRESULT"
                && (f[1] == "D3DXCreateTexture"
                    && f[5] == "pDevice:LPDIRECT3DDEVICE9:ptr:1|Width:UINT:u32:1|Height:UINT:u32:1|MipLevels:UINT:u32:1|Usage:DWORD:u32:1|Format:D3DFORMAT:i32:1|Pool:D3DPOOL:i32:1|ppTexture:LPDIRECT3DTEXTURE9*:ptr:1"
                    || f[1] == "D3DXCheckTextureRequirements"
                    && f[5] == "pDevice:LPDIRECT3DDEVICE9:ptr:1|pWidth:UINT*:ptr:1|pHeight:UINT*:ptr:1|pNumMipLevels:UINT*:ptr:1|Usage:DWORD:u32:1|pFormat:D3DFORMAT*:ptr:1|Pool:D3DPOOL:i32:1");
            bool d3dxGraphics = f.Length == 6 && f[0] == "d3dx9_43.dll" && f[3] == "i32" && f[4] == "HRESULT"
                && f[5] == (f[1] switch {
                    "D3DXCreateLine" => "pDevice:LPDIRECT3DDEVICE9:ptr:1|ppLine:LPD3DXLINE*:ptr:1",
                    "D3DXCreateSphere" => "pDevice:LPDIRECT3DDEVICE9:ptr:1|Radius:FLOAT:f32:1|Slices:UINT:u32:1|Stacks:UINT:u32:1|ppMesh:LPD3DXMESH*:ptr:1|ppAdjacency:LPD3DXBUFFER*:ptr:1",
                    "D3DXCreateTextureFromFileInMemory" => "pDevice:LPDIRECT3DDEVICE9:ptr:1|pSrcData:LPCVOID:ptr:1|SrcDataSize:UINT:u32:1|ppTexture:LPDIRECT3DTEXTURE9*:ptr:1",
                    "D3DXLoadMeshFromXInMemory" => "Memory:LPCVOID:ptr:1|SizeOfMemory:DWORD:u32:1|Options:DWORD:u32:1|pD3DDevice:LPDIRECT3DDEVICE9:ptr:1|ppAdjacency:LPD3DXBUFFER*:ptr:1|ppMaterials:LPD3DXBUFFER*:ptr:1|ppEffectInstances:LPD3DXBUFFER*:ptr:1|pNumMaterials:DWORD*:ptr:1|ppMesh:LPD3DXMESH*:ptr:1",
                    _ => null,
                });
            // The old RTL export is absent from WinMD. Its BOOLEAN (AL) return
            // and RET 16 are verified by the Microsoft x86 wrapper and SDK
            // import library; the WithStatus documentation supplies its four
            // pointer declarations, without aliasing that NTSTATUS return.
            bool ntPath = f.Length == 6 && f[0] == "ntdll.dll" && f[1] == "RtlDosPathNameToNtPathName_U"
                && f[3] == "u32" && f[4] == "Windows.Win32.Foundation.BOOLEAN"
                && f[5] == "DosFileName:Windows.Win32.Foundation.PCWSTR:str16:1|NtFileName:Windows.Win32.Foundation.UNICODE_STRING*:ptr:1|FilePart:Windows.Win32.Foundation.PWSTR*:ptr:1|RelativeName:void*:ptr:1";
            bool ntDirectory = f.Length == 6 && f[0] == "ntdll.dll"
                && (f[1] == "RtlSetCurrentDirectory_U" && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.NTSTATUS"
                    && f[5] == "PathName:Windows.Win32.Foundation.UNICODE_STRING*:ptr:1"
                    || f[1] == "RtlGetCurrentDirectory_U" && f[3] == "u32" && f[4] == "u32"
                    && f[5] == "BufferLength:u32:u32:1|Buffer:Windows.Win32.Foundation.PWSTR:str16:1");
            bool ntLoaderLock = f.Length == 6 && f[0] == "ntdll.dll" && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.NTSTATUS"
                && (f[1] == "LdrLockLoaderLock" && f[5] == "Flags:u32:u32:1|Disposition:u32*:ptr:1|Cookie:void**:ptr:1"
                    || f[1] == "LdrUnlockLoaderLock" && f[5] == "Flags:u32:u32:1|Cookie:void*:ptr:1");
            bool ntStrings = f.Length == 6 && f[0] == "ntdll.dll"
                && (f[1] == "RtlEqualUnicodeString" && f[3] == "u32" && f[4] == "Windows.Win32.Foundation.BOOLEAN"
                    && f[5] == "String1:Windows.Win32.Foundation.UNICODE_STRING*:ptr:1|String2:Windows.Win32.Foundation.UNICODE_STRING*:ptr:1|CaseInSensitive:Windows.Win32.Foundation.BOOLEAN:u32:1"
                    || f[1] == "RtlInitAnsiString" && f[3] == "void" && f[4] == "void"
                    && f[5] == "DestinationString:Windows.Win32.Foundation.ANSI_STRING*:ptr:1|SourceString:Windows.Win32.Foundation.PCSTR:str8:1");
            bool ntProcedure = f.Length == 6 && f[0] == "ntdll.dll" && f[1] == "LdrGetProcedureAddress"
                && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.NTSTATUS"
                && f[5] == "DllHandle:void*:ptr:1|ProcedureName:Windows.Win32.Foundation.ANSI_STRING*:ptr:1|ProcedureNumber:u32:u32:1|ProcedureAddress:void**:ptr:1";
            bool ntLibrary = f.Length == 6 && f[0] == "ntdll.dll" && f[1] == "LdrLoadDll"
                && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.NTSTATUS"
                && f[5] == "DllPath:Windows.Win32.Foundation.PCWSTR:str16:1|DllCharacteristics:u32*:ptr:1|DllName:Windows.Win32.Foundation.UNICODE_STRING*:ptr:1|DllHandle:void**:ptr:1";
            bool ntShutdown = f.Length == 6 && f[0] == "ntdll.dll" && f[1] == "LdrShutdownProcess"
                && f[3] == "void" && f[4] == "void" && f[5] == "";
            bool ntDelay = f.Length == 6 && f[0] == "ntdll.dll" && f[1] == "NtDelayExecution"
                && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.NTSTATUS"
                && f[5] == "Alertable:Windows.Win32.Foundation.BOOLEAN:u32:1|DelayInterval:LARGE_INTEGER*:ptr:1";
            bool ntHeap = f.Length == 6 && f[0] == "ntdll.dll"
                && (f[1] == "RtlAllocateHeap" && f[3] == "ptr" && f[4] == "void*"
                    && f[5] == "HeapHandle:void*:ptr:1|Flags:u32:u32:1|Size:usize:u32:1"
                    || f[1] == "RtlFreeHeap" && f[3] == "u32" && f[4] == "LOGICAL"
                    && f[5] == "HeapHandle:void*:ptr:1|Flags:u32:u32:1|BaseAddress:void*:ptr:1");
            bool ntHeapLock = f.Length == 6 && f[0] == "ntdll.dll"
                && new[] { "RtlLockHeap", "RtlUnlockHeap" }.Contains(f[1])
                && f[3] == "u32" && f[4] == "Windows.Win32.Foundation.BOOLEAN"
                && f[5] == "HeapHandle:Windows.Win32.Foundation.HANDLE:handle:1";
            bool ntTerminateProcess = f.Length == 6 && f[0] == "ntdll.dll"
                && new[] { "NtTerminateProcess", "ZwTerminateProcess" }.Contains(f[1])
                && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.NTSTATUS"
                && f[5] == "ProcessHandle:Windows.Win32.Foundation.HANDLE:handle:1|ExitStatus:Windows.Win32.Foundation.NTSTATUS:i32:1";
            bool ntThreadOpen = f.Length == 6 && f[0] == "ntdll.dll"
                && new[] { "NtOpenThread", "ZwOpenThread" }.Contains(f[1])
                && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.NTSTATUS"
                && f[5] == "ThreadHandle:Windows.Win32.Foundation.HANDLE*:ptr:1|DesiredAccess:u32:u32:1|ObjectAttributes:OBJECT_ATTRIBUTES*:ptr:1|ClientId:CLIENT_ID*:ptr:1";
            bool ntThreadContext = f.Length == 6 && f[0] == "ntdll.dll" && new[] { "NtGetContextThread", "NtSetContextThread" }.Contains(f[1])
                && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.NTSTATUS"
                && f[5] == "ThreadHandle:Windows.Win32.Foundation.HANDLE:handle:1|ThreadContext:CONTEXT*:ptr:1";
            bool ntAllocation = f.Length == 6 && f[0] == "ntdll.dll" && f[1] == "NtAllocateVirtualMemory"
                && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.NTSTATUS"
                && f[5] == "ProcessHandle:Windows.Win32.Foundation.HANDLE:handle:1|BaseAddress:void**:ptr:1|ZeroBits:usize:u32:1|RegionSize:usize*:ptr:1|AllocationType:u32:u32:1|Protect:u32:u32:1";
            bool ntMemoryWrite = f.Length == 6 && f[0] == "ntdll.dll" && f[1] == "NtWriteVirtualMemory"
                && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.NTSTATUS"
                && f[5] == "ProcessHandle:Windows.Win32.Foundation.HANDLE:handle:1|BaseAddress:void*:ptr:1|Buffer:void*:ptr:1|NumberOfBytesToWrite:usize:u32:1|NumberOfBytesWritten:usize*:ptr:1";
            bool ntCache = f.Length == 6 && f[0] == "ntdll.dll" && f[1] == "NtFlushInstructionCache"
                && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.NTSTATUS"
                && f[5] == "ProcessHandle:Windows.Win32.Foundation.HANDLE:handle:1|BaseAddress:void*:ptr:1|RegionSize:usize:u32:1";
            bool ntRegistryOpen = f.Length == 6 && f[0] == "ntdll.dll"
                && new[] { "NtOpenKey", "ZwOpenKey" }.Contains(f[1])
                && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.NTSTATUS"
                && f[5] == "KeyHandle:Windows.Win32.Foundation.HANDLE*:ptr:1|DesiredAccess:u32:u32:1|ObjectAttributes:OBJECT_ATTRIBUTES*:ptr:1";
            bool internalProcess = f.Length == 6 && f[0] == "kernel32.dll" && f[1] == "CreateProcessInternalW"
                && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.BOOL"
                && f[5] == "hToken:Windows.Win32.Foundation.HANDLE:handle:1|lpApplicationName:Windows.Win32.Foundation.PCWSTR:str16:1|lpCommandLine:Windows.Win32.Foundation.PWSTR:str16:1|lpProcessAttributes:Windows.Win32.Security.SECURITY_ATTRIBUTES*:ptr:1|lpThreadAttributes:Windows.Win32.Security.SECURITY_ATTRIBUTES*:ptr:1|bInheritHandles:Windows.Win32.Foundation.BOOL:i32:1|dwCreationFlags:u32:u32:1|lpEnvironment:void*:ptr:1|lpCurrentDirectory:Windows.Win32.Foundation.PCWSTR:str16:1|lpStartupInfo:STARTUPINFOW*:ptr:1|lpProcessInformation:PROCESS_INFORMATION*:ptr:1|hNewToken:Windows.Win32.Foundation.HANDLE*:ptr:1";
            // User-mode Nt/Zw share one native service. This sole alias uses
            // the SDK winternl.h NtCreateFile declaration and both SDK x86
            // import symbols @44, without projecting other native services.
            bool ntCreate = f.Length == 6 && f[0] == "ntdll.dll" && f[1] == "ZwCreateFile"
                && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.NTSTATUS"
                && f[5] == "FileHandle:Windows.Win32.Foundation.HANDLE*:ptr:1|DesiredAccess:u32:u32:1|ObjectAttributes:OBJECT_ATTRIBUTES*:ptr:1|IoStatusBlock:IO_STATUS_BLOCK*:ptr:1|AllocationSize:LARGE_INTEGER*:ptr:1|FileAttributes:u32:u32:1|ShareAccess:u32:u32:1|CreateDisposition:u32:u32:1|CreateOptions:u32:u32:1|EaBuffer:void*:ptr:1|EaLength:u32:u32:1";
            // Microsoft Learn's WDM declaration and both SDK ntdll.lib @20
            // symbols supply this one observed native query, absent in WinMD.
            bool ntQuery = f.Length == 6 && f[0] == "ntdll.dll" && f[1] == "ZwQueryInformationFile"
                && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.NTSTATUS"
                && f[5] == "FileHandle:Windows.Win32.Foundation.HANDLE:handle:1|IoStatusBlock:IO_STATUS_BLOCK*:ptr:1|FileInformation:void*:ptr:1|Length:u32:u32:1|FileInformationClass:FILE_INFORMATION_CLASS:i32:1";
            bool ntSet = f.Length == 6 && f[0] == "ntdll.dll"
                && new[] { "NtSetInformationFile", "ZwSetInformationFile" }.Contains(f[1])
                && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.NTSTATUS"
                && f[5] == "FileHandle:Windows.Win32.Foundation.HANDLE:handle:1|IoStatusBlock:IO_STATUS_BLOCK*:ptr:1|FileInformation:void*:ptr:1|Length:u32:u32:1|FileInformationClass:FILE_INFORMATION_CLASS:i32:1";
            bool ntRead = f.Length == 6 && f[0] == "ntdll.dll" && new[] { "ZwReadFile", "NtWriteFile", "ZwWriteFile" }.Contains(f[1])
                && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.NTSTATUS"
                && f[5] == "FileHandle:Windows.Win32.Foundation.HANDLE:handle:1|Event:Windows.Win32.Foundation.HANDLE:handle:1|ApcRoutine:PIO_APC_ROUTINE:ptr:1|ApcContext:void*:ptr:1|IoStatusBlock:IO_STATUS_BLOCK*:ptr:1|Buffer:void*:ptr:1|Length:u32:u32:1|ByteOffset:LARGE_INTEGER*:ptr:1|Key:u32*:ptr:1";
            bool ntClose = f.Length == 6 && f[0] == "ntdll.dll" && f[1] == "ZwClose"
                && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.NTSTATUS"
                && f[5] == "Handle:Windows.Win32.Foundation.HANDLE:handle:1";
            // ntifs.h and the SDK x86 ntdll.lib @24/@16 imports establish only
            // these four VM declarations; no general native-service projection.
            bool ntAllocate = f.Length == 6 && f[0] == "ntdll.dll"
                && f[1] == "ZwAllocateVirtualMemory"
                && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.NTSTATUS"
                && f[5] == "ProcessHandle:Windows.Win32.Foundation.HANDLE:handle:1|BaseAddress:void**:ptr:1|ZeroBits:usize:u32:1|RegionSize:usize*:ptr:1|AllocationType:u32:u32:1|Protect:u32:u32:1";
            bool ntFree = f.Length == 6 && f[0] == "ntdll.dll"
                && new[] { "NtFreeVirtualMemory", "ZwFreeVirtualMemory" }.Contains(f[1])
                && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.NTSTATUS"
                && f[5] == "ProcessHandle:Windows.Win32.Foundation.HANDLE:handle:1|BaseAddress:void**:ptr:1|RegionSize:usize*:ptr:1|FreeType:u32:u32:1";
            bool ntMemoryQuery = f.Length == 6 && f[0] == "ntdll.dll" && f[1] == "ZwQueryVirtualMemory"
                && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.NTSTATUS"
                && f[5] == "ProcessHandle:Windows.Win32.Foundation.HANDLE:handle:1|BaseAddress:void*:ptr:1|MemoryInformationClass:MEMORY_INFORMATION_CLASS:i32:1|MemoryInformation:void*:ptr:1|MemoryInformationLength:usize:u32:1|ReturnLength:usize*:ptr:1";
            bool ntContinue = f.Length == 6 && f[0] == "ntdll.dll" && f[1] == "NtContinue"
                && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.NTSTATUS"
                && f[5] == "ContextRecord:CONTEXT*:ptr:1|TestAlert:Windows.Win32.Foundation.BOOLEAN:u32:1";
            // The observed eager initializer requires these exact declarations.
            // SDK import decorations independently establish their x86 widths;
            // unimplemented entries retain strict generated thunks.
            int ntInitializerWords = f.Length == 6 && f[0] == "ntdll.dll" ? f[1] switch {
                "NtQuerySection" or "NtQueryKey" or "NtQueryObject" or "NtReadVirtualMemory" or "NtQueryInformationFile" => 5,
                "RtlQueryEnvironmentVariable_U" => 3,
                "NtCreateKey" or "NtDuplicateObject" => 7,
                "NtEnumerateKey" or "NtEnumerateValueKey" or "NtQueryVirtualMemory" => 6,
                "NtSetInformationProcess" or "CsrClientCallServer" => 4,
                "NtResumeThread" or "NtQueryFullAttributesFile" or "NtQueryAttributesFile" => 2,
                "RtlAcquirePebLock" or "RtlReleasePebLock" => 0,
                "NtCreateFile" or "NtQueryDirectoryFile" => 11,
                "NtReadFile" => 9,
                _ => -1
            } : -1;
            bool ntInitializer = ntInitializerWords >= 0
                && f[3] == (ntInitializerWords == 0 ? "void" : "i32")
                && f[4] == (ntInitializerWords == 0 ? "void" : "Windows.Win32.Foundation.NTSTATUS")
                && f[5].Split('|', StringSplitOptions.RemoveEmptyEntries).Length == ntInitializerWords;
            bool directInput = f.Length == 6 && f[0] == "dinput.dll"
                && new[] { "DirectInputCreateA", "DirectInputCreateW" }.Contains(f[1])
                && f[3] == "i32" && f[4] == "HRESULT" && f[5].Split('|').Length == 4;
            // Legacy desktop declaration plus the SDK's _EnableEUDC@4 import.
            bool equalGuid = f.Length == 6 && f[0] == "ole32.dll" && f[1] == "IsEqualGUID"
                && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.BOOL"
                && f[5] == "rguid1:System.Guid*:ptr:1|rguid2:System.Guid*:ptr:1";
            // d3d8.h: IDirect3D8 * WINAPI Direct3DCreate8(UINT SDKVersion).
            bool direct3d8 = f.Length == 6 && f[0] == "d3d8.dll" && f[1] == "Direct3DCreate8"
                && f[3] == "ptr" && f[4] == "IDirect3D8*" && f[5] == "SDKVersion:UINT:u32:1";
            bool eudc = f.Length == 6 && f[0] == "gdi32.dll" && f[1] == "EnableEUDC"
                && f[3] == "i32" && f[4] == "Windows.Win32.Foundation.BOOL"
                && f[5] == "fEnableEUDC:Windows.Win32.Foundation.BOOL:i32:1";
            if (!mciWnd && ((!vcm && !drawDibOpen && !drawDib && !amErrorText && !d3dx && !d3dxEffect && !d3dxStack && !d3dxSave && !d3dxTexture && !d3dxTextureCreate && !d3dxGraphics && !ntPath && !ntDirectory && !ntLoaderLock && !ntStrings && !ntProcedure && !ntLibrary && !ntShutdown && !ntHeap && !ntHeapLock && !ntDelay && !internalProcess && !ntRegistryOpen && !ntCache && !ntMemoryWrite && !ntAllocation && !ntThreadContext && !ntThreadOpen && !ntTerminateProcess && !ntCreate && !ntQuery && !ntSet && !ntRead && !ntClose && !ntAllocate && !ntFree && !ntMemoryQuery && !ntContinue && !ntInitializer && !directInput && !direct3d8 && !eudc && !equalGuid) || f[2] != "stdcall"))
                throw new InvalidDataException("Invalid scoped SDK x86 signature: " + row);
            if (d3dx) {
                int expected = f[1] switch { "D3DXMatrixMultiply" or "D3DXVec4Transform" or "D3DXVec3TransformCoord" or "D3DXVec3Transform" or "D3DXVec2Transform" or "D3DXVec2TransformCoord" or "D3DXVec2TransformNormal" => 3, "D3DXMatrixTranspose" or "D3DXMatrixRotationY" or "D3DXMatrixRotationX" or "D3DXMatrixRotationZ" => 2, "D3DXMatrixScaling" or "D3DXMatrixTranslation" or "D3DXMatrixRotationYawPitchRoll" => 4, "D3DXMatrixPerspectiveFovLH" => 5, "D3DXMatrixLookAtLH" => 4, "D3DXVec3Project" or "D3DXVec3CatmullRom" => 6, "D3DXMatrixTransformation2D" => 7, _ => 0 };
                if (f[5].Split('|', StringSplitOptions.RemoveEmptyEntries).Length != expected)
                    throw new InvalidDataException("D3DX x86 stack contract changed: " + row);
                string scalarDeclaration = f[1] switch {
                    "D3DXMatrixScaling" => "pOut:D3DXMATRIX*:ptr:1|sx:FLOAT:f32:1|sy:FLOAT:f32:1|sz:FLOAT:f32:1",
                    "D3DXMatrixTranslation" => "pOut:D3DXMATRIX*:ptr:1|x:FLOAT:f32:1|y:FLOAT:f32:1|z:FLOAT:f32:1",
                    "D3DXMatrixRotationYawPitchRoll" => "pOut:D3DXMATRIX*:ptr:1|Yaw:FLOAT:f32:1|Pitch:FLOAT:f32:1|Roll:FLOAT:f32:1",
                    "D3DXMatrixRotationY" or "D3DXMatrixRotationX" or "D3DXMatrixRotationZ" => "pOut:D3DXMATRIX*:ptr:1|Angle:FLOAT:f32:1",
                    "D3DXMatrixPerspectiveFovLH" => "pOut:D3DXMATRIX*:ptr:1|fovy:FLOAT:f32:1|Aspect:FLOAT:f32:1|zn:FLOAT:f32:1|zf:FLOAT:f32:1",
                    "D3DXVec3CatmullRom" => "pOut:D3DXVECTOR3*:ptr:1|pV0:const D3DXVECTOR3*:ptr:1|pV1:const D3DXVECTOR3*:ptr:1|pV2:const D3DXVECTOR3*:ptr:1|pV3:const D3DXVECTOR3*:ptr:1|s:FLOAT:f32:1",
                    "D3DXMatrixTransformation2D" => "pOut:D3DXMATRIX*:ptr:1|pScalingCenter:const D3DXVECTOR2*:ptr:1|ScalingRotation:FLOAT:f32:1|pScaling:const D3DXVECTOR2*:ptr:1|pRotationCenter:const D3DXVECTOR2*:ptr:1|Rotation:FLOAT:f32:1|pTranslation:const D3DXVECTOR2*:ptr:1",
                    _ => null
                };
                if (d3dxScalars && f[5] != scalarDeclaration)
                    throw new InvalidDataException("D3DX scalar matrix declaration changed: " + row);
                if (f[1] == "D3DXVec4Transform" && f[5] != "pOut:D3DXVECTOR4*:ptr:1|pV:const D3DXVECTOR4*:ptr:1|pM:const D3DXMATRIX*:ptr:1")
                    throw new InvalidDataException("D3DX vector4 declaration changed: " + row);
                if (f[1].StartsWith("D3DXVec2Transform", StringComparison.Ordinal)) {
                    string outputType = f[1] == "D3DXVec2Transform" ? "D3DXVECTOR4*" : "D3DXVECTOR2*";
                    if (f[5] != "pOut:" + outputType + ":ptr:1|pV:const D3DXVECTOR2*:ptr:1|pM:const D3DXMATRIX*:ptr:1")
                        throw new InvalidDataException("D3DX vector2 declaration changed: " + row);
                }
                if (f[1] == "D3DXVec3TransformCoord" && f[5] != "pOut:D3DXVECTOR3*:ptr:1|pV:const D3DXVECTOR3*:ptr:1|pM:const D3DXMATRIX*:ptr:1"
                    || f[1] == "D3DXVec3Transform" && f[5] != "pOut:D3DXVECTOR4*:ptr:1|pV:const D3DXVECTOR3*:ptr:1|pM:const D3DXMATRIX*:ptr:1")
                    throw new InvalidDataException("D3DX vector3 declaration changed: " + row);
            }
            if (d3dxEffect && f[5].Split('|').Length != (f[1] == "D3DXCreateEffect" ? 9 : 3))
                throw new InvalidDataException("D3DX Effect x86 stack contract changed: " + row);
            foreach (var parameter in f[5].Split('|', StringSplitOptions.RemoveEmptyEntries))
            {
                var p = parameter.Split(':');
                if (p.Length != 4 || !(equalGuid ? p[2] == "ptr" : mciWnd ? new[] { "handle", "u32", "str8", "str16" }.Contains(p[2]) : drawDib ? new[] { "handle", "ptr", "u32", "i32" }.Contains(p[2]) : ntCache ? new[] { "handle", "ptr", "u32" }.Contains(p[2]) : ntMemoryWrite ? new[] { "handle", "ptr", "u32" }.Contains(p[2]) : ntAllocation ? new[] { "handle", "ptr", "u32" }.Contains(p[2]) : ntTerminateProcess ? new[] { "handle", "i32" }.Contains(p[2]) : ntThreadOpen ? new[] { "ptr", "u32" }.Contains(p[2]) : ntThreadContext ? new[] { "handle", "ptr" }.Contains(p[2]) : internalProcess ? new[] { "ptr", "handle", "u32", "i32", "str16" }.Contains(p[2]) : ntHeapLock ? p[2] == "handle" : ntHeap ? new[] { "ptr", "u32" }.Contains(p[2]) : ntDelay ? new[] { "ptr", "u32" }.Contains(p[2]) : ntLibrary ? new[] { "ptr", "str16" }.Contains(p[2]) : ntProcedure ? new[] { "ptr", "u32" }.Contains(p[2]) : ntStrings ? new[] { "ptr", "u32", "str8" }.Contains(p[2]) : ntLoaderLock || ntRegistryOpen ? new[] { "ptr", "u32" }.Contains(p[2]) : ntDirectory ? new[] { "ptr", "str16", "u32" }.Contains(p[2]) : ntPath ? new[] { "ptr", "str16" }.Contains(p[2]) : ntCreate ? new[] { "ptr", "u32" }.Contains(p[2]) : ntQuery || ntSet || ntInitializer ? new[] { "handle", "ptr", "u32", "i32" }.Contains(p[2]) : ntRead || ntAllocate || ntFree || directInput ? new[] { "handle", "ptr", "u32" }.Contains(p[2]) : ntMemoryQuery ? new[] { "handle", "ptr", "i32", "u32" }.Contains(p[2]) : ntContinue ? new[] { "ptr", "u32" }.Contains(p[2]) : ntClose ? p[2] == "handle" : d3dx ? (p[2] == "ptr" || d3dxScalars && p[2] == "f32") : d3dxEffect || d3dxStack ? new[] { "ptr", "u32" }.Contains(p[2]) : d3dxSave ? new[] { "ptr", "i32", "str16" }.Contains(p[2]) : d3dxGraphics ? new[] { "ptr", "u32", "f32" }.Contains(p[2]) : d3dxTexture || d3dxTextureCreate ? new[] { "ptr", "u32", "i32" }.Contains(p[2]) : new[] { "u32", "i32", "str8" }.Contains(p[2])) || p[3] != "1")
                    throw new InvalidDataException("Invalid SDK x86 parameter: " + parameter);
            }
            var key = f[0] + "\t" + f[1];
            if (rows.TryGetValue(key, out var prior) && prior != row)
                throw new InvalidDataException("Conflicting SDK x86 signature: " + key);
            rows[key] = row;
        }
        // User-mode Nt/Zw exports have the same ABI. Derive missing Zw
        // declarations from their owned Nt source instead of copying signatures.
        foreach (var source in rows.Values.Where(row => row.StartsWith("ntdll.dll\tNt", StringComparison.Ordinal)).ToArray())
        {
            var f = source.Split('\t');
            string key = "ntdll.dll\tZw" + f[1].Substring(2);
            if (!rows.ContainsKey(key)) rows[key] = key + "\t" + string.Join("\t", f.Skip(2));
        }
        string[] sigHeader = arch.Arch == TargetArch.X86
            ? new[] { "# Generated by tools/abi/Metadata.cs from pinned Windows.Win32.winmd, selected legacy exports/aliases and SDK supplemental declarations; do not edit.", "# dll\tname\tconvention\treturn kind\treturn type\tparameters (name:type:kind:stack words)" }
            : new[] { "# Generated by tools/abi/Metadata.cs (" + arch.Name + ") from pinned Windows.Win32.winmd, selected legacy exports/aliases and SDK supplemental declarations; do not edit.", "# dll\tname\tconvention\treturn kind\treturn type\tparameters (name:type:kind:abi slots)" };
        WriteTsv(output, "signatures.tsv", sigHeader.Concat(rows.Values));

        string structsHeader = arch.Arch == TargetArch.X86
            ? "// Generated from pinned Windows.Win32.winmd, x86 only.\n#![allow(non_snake_case)]\n"
            : "// Generated from pinned Windows.Win32.winmd, " + arch.Name + " (LLP64).\n#![allow(non_snake_case)]\n";
        var structs = new StringBuilder(structsHeader);
        var structNames = new[] { "FILETIME", "SYSTEMTIME", "POINT", "POINTS", "RECT", "TOUCHINPUT", "GESTUREINFO", "BLENDFUNCTION", "TRIVERTEX", "GRADIENT_RECT", "GRADIENT_TRIANGLE", "SECURITY_ATTRIBUTES", "D3DPRESENT_PARAMETERS", "D3DLOCKED_RECT", "D3DSURFACE_DESC", "D3DVIEWPORT9", "D3DVERTEXBUFFER_DESC", "D3DINDEXBUFFER_DESC", "D3DDISPLAYMODE", "D3DDISPLAYMODEEX", "D3DDISPLAYMODEFILTER", "D3DDEVICE_CREATION_PARAMETERS", "D3DVSHADERCAPS2_0", "D3DPSHADERCAPS2_0", "D3DCAPS9", "D3DADAPTER_IDENTIFIER9", "DDDEVICEIDENTIFIER2", "STATSTG", "SAFEARRAYBOUND", "SAFEARRAY", "TYPEDESC", "ELEMDESC", "FUNCDESC", "VARDESC", "TYPEATTR", "TLIBATTR", "FONTDESC", "PICTDESC", "MULTI_QI", "COSERVERINFO" };
        string input = Path.GetDirectoryName(modulesFile);
        var graphicsStructs = GraphicsRecords.Select(types.Find).ToHashSet();
        var byName = types.Definitions.ToDictionary(h => FullName(r, h));
        void IncludeRecord(string name)
        {
            if (!byName.TryGetValue(name, out var h)) return;
            var d = r.GetTypeDefinition(h);
            string scope = GraphicsScope(name);
            if (scope is not ("Direct3D10" or "Direct3D11" or "Dxgi" or "Direct3D") || name.Contains('+')
                || FullName(r, d.BaseType) != "System.ValueType"
                || HasAttribute(r, d.GetCustomAttributes(), "NativeTypedefAttribute")) return;
            graphicsStructs.Add(h);
        }
        var interfaces = GraphicsInterfaces.Select(types.Find).ToArray();
        foreach (var h in interfaces)
            foreach (var mh in ComMethods(r, types, h))
            {
                var sig = r.GetMethodDefinition(mh).DecodeSignature(types, null);
                foreach (var t in sig.ParameterTypes.Append(sig.ReturnType))
                {
                    string name = t.Name.TrimEnd('*');
                    IncludeRecord(name);
                    referenced.Add(name);
                }
            }
        foreach (var h in types.Definitions)
        {
            string name = r.GetString(r.GetTypeDefinition(h).Name);
            if (GraphicsPayload(name)) IncludeRecord(FullName(r, h));
        }
        // Walk nested records and unions for by-value dependencies. Pointers keep their target architecture width.
        var pending = new Queue<TypeDefinitionHandle>(graphicsStructs);
        var known = graphicsStructs.ToHashSet();
        while (pending.TryDequeue(out var h))
            foreach (var f in r.GetTypeDefinition(h).GetFields().Select(r.GetFieldDefinition))
            {
                if ((f.Attributes & FieldAttributes.Static) != 0) continue;
                var t = f.DecodeSignature(types, null);
                string name = t.Name.Split('[')[0];
                referenced.Add(name);
                if (!byName.TryGetValue(name, out var target) || t.Kind != "aggregate" || !known.Add(target))
                    continue;
                pending.Enqueue(target);
                IncludeRecord(name);
                // An anonymous union can embed a named descriptor outside the graphics namespaces.
                if (!name.Contains('+') && !structNames.Contains(r.GetString(r.GetTypeDefinition(target).Name))
                    && !HasAttribute(r, r.GetTypeDefinition(target).GetCustomAttributes(), "NativeTypedefAttribute"))
                    graphicsStructs.Add(target);
            }
        var graphicsNames = graphicsStructs.Select(h => r.GetString(r.GetTypeDefinition(h).Name)).ToHashSet();
        structNames = structNames.Concat(graphicsNames.OrderBy(name => name, StringComparer.Ordinal)).Distinct().ToArray();
        var probe = new StringBuilder("""
            #define DIRECT3D_VERSION 0x0700
            #include <d3d.h>
            #include <d3d10_1.h>
            #include <d3d11_4.h>
            #include <dxgi1_6.h>
            #include <stddef.h>
            #include "gfx-layout-sdk.h"
            #include <stdio.h>

            int main(void) {
            """);
        probe.Append('\n');
        probe.Append("    puts(\"# " + arch.Name + " Windows records from the SDK/MinGW sizeof, alignof and offsetof probe.\");\n");
        void Probe(string label, string expression) =>
            probe.Append("    printf(\"" + label + "\\t%u\\n\", (unsigned)(" + expression + "));\n");
        string NativeField(FieldDefinition f)
        {
            string field = r.GetString(f.Name);
            if (field.StartsWith("Anonymous", StringComparison.Ordinal))
            {
                var child = byName[f.DecodeSignature(types, null).Name];
                return NativeField(r.GetFieldDefinition(r.GetTypeDefinition(child).GetFields().First()));
            }
            return field;
        }
        void GuestRecord(string name, int size)
        {
            // x86 passes aggregates inline as 4-byte stack words via crate::GuestArg.
            // Microsoft x64 passes aggregates of size 1, 2, 4, or 8 bytes in a single
            // 64-bit slot and all other aggregates (such as 16-byte RECT) indirectly by
            // pointer in a single slot, so omit x86 multi-word stack GuestArg impls for amd64.
            if (!arch.EmitsX86GuestArg) return;
            // Large output records are pointer-only, beyond the by-value ABI's
            // bounded stack word count. GuestPtr<T> still supports their Pod.
            int words = Round(size, 4) / 4;
            if (words <= byte.MaxValue)
                structs.Append("impl crate::GuestArg for " + name + " {\n    const KIND: crate::AbiKind = crate::AbiKind::Aggregate;\n    const WORDS: u8 = " + words + ";\n    fn decode(args: &mut crate::Arguments<'_>) -> Result<Self, adv_cpu::backend::MemFault> { args.pod() }\n}\n");
        }
        bool firstGraphicsRecord = true;
        foreach (string name in structNames)
        {
            var h = types.Find(name);
            var d = r.GetTypeDefinition(h);
            var t = types.GetTypeFromDefinition(r, h, 0x11);
            if (t.Kind != "aggregate") throw new InvalidDataException("not a struct: " + name + " (" + t.Kind + "; " + string.Join(", ", d.GetFields().Select(f => { var field = r.GetFieldDefinition(f); var value = field.DecodeSignature(types, null); return r.GetString(field.Name) + ":" + value.Name + ":" + value.Kind; })) + ")");
            var fields = d.GetFields().Select(r.GetFieldDefinition)
                .Where(f => (f.Attributes & FieldAttributes.Static) == 0).ToArray();
            bool floatFields = fields.Any(f => f.DecodeSignature(types, null).Kind is "f32" or "f64");
            bool graphics = graphicsNames.Contains(name);
            if (graphics && firstGraphicsRecord)
            {
                structs.Append("// Graphics records.\n");
                firstGraphicsRecord = false;
            }
            if (!string.IsNullOrEmpty(layoutProbe) && graphics)
            {
                Probe(name + "\\tsize", "sizeof(" + name + ")");
                Probe(name + "\\talign", "_Alignof(" + name + ")");
                foreach (var f in fields)
                    Probe(name + "\\t" + Project(f).Name, "offsetof(" + name + ", " + NativeField(f) + ")");
            }
            bool manualDefault = fields.Any(f => { var ft = f.DecodeSignature(types, null); return ft.Rust.StartsWith("[") && ft.Size > 32; });
            // Legacy headers give the same storage several field spellings.
            // Keep its first spelling when every alias has the same type.
            (string Name, Ty Type) Project(FieldDefinition f)
            {
                string field = r.GetString(f.Name);
                var type = f.DecodeSignature(types, null);
                if (graphics && field.StartsWith("Anonymous", StringComparison.Ordinal))
                {
                    var members = r.GetTypeDefinition(byName[type.Name]).GetFields().Select(r.GetFieldDefinition).ToArray();
                    var first = members[0].DecodeSignature(types, null);
                    if (first.Size == type.Size && members.All(member => member.DecodeSignature(types, null) == first))
                        return (r.GetString(members[0].Name), first);
                }
                return (field == "type" ? "r#type" : field, type);
            }
            int structPack = d.GetLayout().PackingSize;
            if (graphics)
                manualDefault = true;
            string repr = structPack != 0 && fields.Any(f => f.DecodeSignature(types, null).Align > structPack) ? "C, packed(" + structPack + ")" : "C, align(" + t.Align + ")";
            structs.Append("#[repr(" + repr + ")]\n#[derive(Clone, Copy, Debug, " + (manualDefault ? "" : "Default, ") + (graphics ? "" : "PartialEq, " + (floatFields ? "" : "Eq, ")) + "bytemuck::Pod, bytemuck::Zeroable)]\npub struct " + name + " {\n");
            int cursor = 0, padding = 0;
            foreach (var f in fields)
            {
                var (field, ft) = Project(f);
                int at = f.GetOffset();
                if (at < 0) at = Round(cursor, Math.Min(d.GetLayout().PackingSize == 0 ? arch.DefaultPacking : d.GetLayout().PackingSize, ft.Align));
                if (at < cursor) throw new InvalidDataException("overlapping struct fields: " + name);
                if (at > cursor) structs.Append("    pub _padding" + padding++ + ": [u8; " + (at - cursor) + "],\n");
                string rust = ft.Kind == "aggregate" && !ft.Rust.StartsWith("[") && !structNames.Contains(ft.Rust)
                    ? "[u8; " + ft.Size + "]" : ft.Rust;
                structs.Append("    pub " + field + ": " + rust + ",\n");
                cursor = at + ft.Size;
            }
            if (t.Size > cursor) structs.Append("    pub _padding" + padding + ": [u8; " + (t.Size - cursor) + "],\n");
            structs.Append("}\nconst _: () = assert!(core::mem::size_of::<" + name + ">() == " + t.Size + ");\n");
            structs.Append("const _: () = assert!(core::mem::align_of::<" + name + ">() == " + t.Align + ");\n");
            if (manualDefault) structs.Append("impl Default for " + name + " { fn default() -> Self { <Self as bytemuck::Zeroable>::zeroed() } }\n");
            int offset = 0;
            foreach (var f in d.GetFields().Select(f => r.GetFieldDefinition(f)).Where(f => (f.Attributes & FieldAttributes.Static) == 0))
            {
                var (field, fieldType) = Project(f);
                int explicitOffset = f.GetOffset();
                offset = explicitOffset < 0 ? Round(offset, Math.Min(d.GetLayout().PackingSize == 0 ? arch.DefaultPacking : d.GetLayout().PackingSize, fieldType.Align)) : explicitOffset;
                structs.Append("const _: () = assert!(core::mem::offset_of!(" + name + ", " + field + ") == " + offset + ");\n");
                offset += fieldType.Size;
            }
            GuestRecord(name, t.Size);
        }
        foreach (var line in File.ReadLines(Path.Combine(input, "gfx-records-input.tsv")).Where(line => !line.StartsWith('#')))
        {
            var record = line.Split('\t');
            string name = record[0];
            var fields = record[1].Split('|').Select(field => field.Split(':')).ToArray();
            var sizes = fields.Select(field => field[1] == "u16" ? 2 : 4).ToArray();
            int align = sizes.Max(), size = sizes.Sum(), offset = 0;
            structs.Append("#[repr(C)]\n#[derive(Clone, Copy, Debug, Default, bytemuck::Pod, bytemuck::Zeroable)]\npub struct " + name + " {\n");
            foreach (var field in fields)
                structs.Append("    pub " + field[0] + ": " + field[1] + ",\n");
            structs.Append("}\nconst _: () = assert!(core::mem::size_of::<" + name + ">() == " + size + ");\n");
            structs.Append("const _: () = assert!(core::mem::align_of::<" + name + ">() == " + align + ");\n");
            Probe(name + "\\tsize", "sizeof(" + name + ")");
            Probe(name + "\\talign", "_Alignof(" + name + ")");
            for (int i = 0; i < fields.Length; i++)
            {
                string field = fields[i][0];
                structs.Append("const _: () = assert!(core::mem::offset_of!(" + name + ", " + field + ") == " + offset + ");\n");
                Probe(name + "\\t" + field, "offsetof(" + name + ", " + field + ")");
                offset += sizes[i];
            }
            GuestRecord(name, size);
        }
        if (!string.IsNullOrEmpty(layoutProbe))
            File.WriteAllText(layoutProbe, probe.Append("    return 0;\n}\n").ToString(), new UTF8Encoding(false));
        File.WriteAllText(Path.Combine(output, "structs.rs"), structs.ToString(), new UTF8Encoding(false));

        var com = new List<string> { "# Generated " + arch.Name + " COM vtable signatures: interface\tslot\tmethod\treturn kind\treturn type\tparameters (including this)" };
        foreach (string name in new[] { "IDirectDraw", "IDirectDraw7", "IDirectDrawClipper", "IDirectDrawSurface", "IDirectDrawSurface7", "IDirectSound", "IDirectSound8", "IDirectSoundBuffer", "IDirectSoundBuffer8", "IDirectSoundNotify", "IDirectInput8A", "IDirectInput8W", "IDirect3D9", "IDirect3D9Ex", "IDirect3DDevice9", "IDirect3DDevice9Ex", "IDirect3DResource9", "IDirect3DBaseTexture9", "IDirect3DTexture9", "IDirect3DSurface9", "IDirect3DVertexBuffer9", "IDirect3DIndexBuffer9", "IDirect3DSwapChain9", "IDirect3DSwapChain9Ex", "IDirect3DStateBlock9", "IDirect3DVertexDeclaration9", "IDirect3DVertexShader9", "IDirect3DPixelShader9", "IDirect3DQuery9", "IGraphBuilder", "IFilterGraph", "IFilterGraph2", "IMediaControl", "IMediaEvent", "IMediaEventEx", "IMediaEventSink", "IMediaSeeking", "IMediaPosition", "IMediaFilter", "IBasicAudio", "IBasicVideo", "IBasicVideo2", "IVideoWindow", "IBaseFilter", "IEnumFilters", "IEnumPins", "IPin", "IEnumMediaTypes", "IMemInputPin", "IMemAllocator", "IMediaSample", "IAsyncReader", "IReferenceClock", "IFileSourceFilter", "IObjectWithSite", "IGraphConfig", "IGraphVersion", "IVideoFrameStep", "ITfThreadMgr", "ITfDocumentMgr", "ITfContext", "IMalloc", "ISequentialStream", "IStream", "IDMOWrapperFilter", "IWMSyncReader", "IWMSyncReader2", "IWMProfile", "IWMHeaderInfo", "IWMStreamConfig", "IWMMediaProps", "INSSBuffer", "IWMReaderAllocatorEx", "IUnknown", "IDispatch", "IClassFactory", "IMoniker", "IBindCtx", "IRunningObjectTable", "IEnumMoniker", "ITypeLib", "ITypeInfo", "IRecordInfo", "ICreateTypeLib2", "ICreateTypeInfo", "IFont", "IFontDisp", "IPicture", "IPictureDisp", "IErrorInfo", "IShellFolder", "IEnumIDList", "IRunnableObject", "IViewObject", "IClientSecurity" }.Concat(GraphicsInterfaces))
        {
            int slot = 0;
            foreach (var mh in ComMethods(r, types, types.Find(name)))
            {
                var m = r.GetMethodDefinition(mh);
                var sig = m.DecodeSignature(types, null);
                com.Add(name + "\t" + slot++ + "\t" + r.GetString(m.Name) + "\t" + sig.ReturnType.Kind + "\t" + sig.ReturnType.Name + "\tthis:" + name + "*:ptr:1" + (sig.ParameterTypes.Length == 0 ? "" : "|" + Parameters(r, m, sig, arch)));
            }
        }
        if (arch.Arch == TargetArch.X86 && !string.IsNullOrEmpty(sdkSupplement))
        {
            var seen = new HashSet<string>(com.Skip(1).Select(row => string.Join('\t', row.Split('\t').Take(2))));
            var counts = new Dictionary<string, int> { ["IDxDiagProvider"] = 0, ["IDxDiagContainer"] = 0, ["ID3DXEffect"] = 0, ["ID3DXBuffer"] = 0, ["ID3DXMatrixStack"] = 0, ["ID3DXSprite"] = 0, ["IDirectInputA"] = 0, ["IDirectInputW"] = 0, ["IDirectInputDeviceA"] = 0, ["IDirectInputDeviceW"] = 0, ["IDirectInputDevice2A"] = 0, ["IDirectInputDevice2W"] = 0 };
            var legacyGraphics = new HashSet<string>();
            foreach (var row in File.ReadLines(Path.Combine(Path.GetDirectoryName(sdkSupplement), "sdk-com-input.tsv"))
                .Where(line => line.Length != 0 && !line.StartsWith('#')))
            {
                var f = row.Split('\t');
                if (f[0].StartsWith("IDirect3D", StringComparison.Ordinal))
                {
                    if (legacyGraphics.Add(f[0])) counts.Add(f[0], 0);
                }
                if (f.Length != 6 || !counts.ContainsKey(f[0]) || !int.TryParse(f[1], out int slot)
                    || slot != counts[f[0]] || !(legacyGraphics.Contains(f[0]) ? new[] { "i32", "u32", "ptr", "void", "handle" } : new[] { "i32", "u32", "ptr" }).Contains(f[3]))
                    throw new InvalidDataException("Invalid scoped SDK COM signature: " + row);
                foreach (var parameter in f[5].Split('|'))
                {
                    var p = parameter.Split(':');
                    if (p.Length != 4 || !(legacyGraphics.Contains(f[0]) ? new[] { "ptr", "u32", "i32", "f32", "handle" }.Contains(p[2]) : f[0] == "ID3DXEffect" ? new[] { "ptr", "u32", "i32", "f32", "str8" }.Contains(p[2]) : f[0] == "ID3DXMatrixStack" ? new[] { "ptr", "f32" }.Contains(p[2]) : f[0] == "ID3DXSprite" ? new[] { "ptr", "u32" }.Contains(p[2]) : f[0].StartsWith("IDirectInput", StringComparison.Ordinal) ? new[] { "ptr", "u32", "handle" }.Contains(p[2]) : new[] { "ptr", "u32", "str16" }.Contains(p[2])) || p[3] != "1")
                        throw new InvalidDataException("Invalid SDK COM parameter: " + parameter);
                }
                if (!seen.Add(f[0] + "\t" + f[1]))
                    throw new InvalidDataException("Conflicting SDK COM slot: " + row);
                counts[f[0]]++;
                com.Add(row);
            }
            if (counts["IDxDiagProvider"] != 5 || counts["IDxDiagContainer"] != 9)
                throw new InvalidDataException("Incomplete SDK DxDiag vtable declarations");
            if (counts["ID3DXEffect"] != 79)
                throw new InvalidDataException("Incomplete SDK ID3DXEffect vtable declarations");
            if (counts["ID3DXBuffer"] != 5)
                throw new InvalidDataException("Incomplete SDK ID3DXBuffer vtable declarations");
            if (counts["ID3DXMatrixStack"] != 18)
                throw new InvalidDataException("Incomplete SDK ID3DXMatrixStack vtable declarations");
            if (counts["ID3DXSprite"] != 14)
                throw new InvalidDataException("Incomplete SDK ID3DXSprite vtable declarations");
            if (counts["IDirectInputA"] != 8 || counts["IDirectInputW"] != 8
                || counts["IDirectInputDeviceA"] != 18 || counts["IDirectInputDeviceW"] != 18
                || counts["IDirectInputDevice2A"] != 27 || counts["IDirectInputDevice2W"] != 27)
                throw new InvalidDataException("Incomplete SDK legacy DirectInput vtable declarations");
        }
        WriteTsv(output, "com.tsv", com);
        var constants = new SortedSet<string>(StringComparer.Ordinal);
        foreach (var h in types.Definitions)
        {
            var d = r.GetTypeDefinition(h);
            string typeName = FullName(r, h);
            string scope = GraphicsScope(typeName);
            bool graphicsEnum = scope is "Direct3D" or "Direct3D10" or "Direct3D11" or "Dxgi";
            bool enumType = FullName(r, d.BaseType) == "System.Enum";
            foreach (var fh in d.GetFields())
            {
                var f = r.GetFieldDefinition(fh);
                var ch = f.GetDefaultValue();
                if (ch.IsNil) continue;
                string name = r.GetString(f.Name);
                bool limit = typeName == "Windows.Win32.Graphics.Direct3D11.Apis"
                    && name.StartsWith("D3D11_", StringComparison.Ordinal);
                if (limit && r.GetConstant(ch).TypeCode == ConstantTypeCode.String) continue;
                if (!limit && !(enumType && (graphicsEnum || referenced.Contains(typeName)))) continue;
                var c = r.GetConstant(ch);
                var value = r.GetBlobReader(c.Value);
                // Preserve raw bits, including floating-point limit encodings.
                ulong raw = value.Length switch
                {
                    1 => value.ReadByte(), 2 => value.ReadUInt16(), 4 => value.ReadUInt32(), 8 => value.ReadUInt64(),
                    _ => throw new InvalidDataException("unsupported constant " + typeName + "." + name),
                };
                string kind = limit ? f.DecodeSignature(types, null).Kind
                    : HasAttribute(r, d.GetCustomAttributes(), "FlagsAttribute") ? "flags" : "enum";
                constants.Add(typeName + "\t" + name + "\t" + raw.ToString("x") + "\t" + kind);
            }
        }
        var iids = new SortedDictionary<string, Guid>(StringComparer.Ordinal);
        foreach (var h in interfaces)
        {
            var d = r.GetTypeDefinition(h);
            var guid = d.GetCustomAttributes().Single(a => AttributeName(r, a) == "GuidAttribute");
            var value = r.GetBlobReader(r.GetCustomAttribute(guid).Value);
            value.ReadUInt16(); // Attribute prologue.
            iids.Add(r.GetString(d.Name), new Guid(value.ReadBytes(16)));
        }
        foreach (var line in File.ReadLines(Path.Combine(input, "gfx-constants-input.tsv")).Where(line => !line.StartsWith('#')))
            constants.Add(line);
        foreach (var line in File.ReadLines(Path.Combine(input, "gfx-iids-input.tsv")).Where(line => !line.StartsWith('#')))
        {
            var fields = line.Split('\t');
            iids.Add(fields[0], Guid.Parse(fields[1]));
        }
        WriteTsv(output, "constants.tsv", new[] { "# Generated from pinned Win32Metadata and SDK declarations: type\tconstant\thex bits\tkind" }.Concat(constants));
        WriteTsv(output, "gfx-iids.rs", new[] { "// Generated from pinned Win32Metadata and SDK declarations.\n" }.Concat(iids.Select(pair =>
            "pub const IID_" + pair.Key.ToUpperInvariant() + ": crate::com::Iid = [\n    "
            + string.Join(", ", pair.Value.ToByteArray().Select(b => "0x" + b.ToString("x2"))) + ",\n];")));
        Console.WriteLine("Generated " + rows.Count + " " + arch.Name + " exports and " + (com.Count - 1) + " COM slots.");
    }

    static IEnumerable<MethodDefinitionHandle> ComMethods(MetadataReader r, Types types, TypeDefinitionHandle h)
    {
        var d = r.GetTypeDefinition(h);
        foreach (var ih in d.GetInterfaceImplementations())
        {
            var b = r.GetInterfaceImplementation(ih).Interface;
            var baseHandle = b.Kind == HandleKind.TypeDefinition ? (TypeDefinitionHandle)b : types.Find(FullName(r, b).Split('.').Last());
            foreach (var m in ComMethods(r, types, baseHandle)) yield return m;
        }
        foreach (var m in d.GetMethods()) yield return m;
    }
}
