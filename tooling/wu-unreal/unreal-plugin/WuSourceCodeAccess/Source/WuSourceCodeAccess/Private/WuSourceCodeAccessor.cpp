#include "WuSourceCodeAccessor.h"

#include "HAL/FileManager.h"
#include "HAL/PlatformMisc.h"
#include "HAL/PlatformProcess.h"
#include "Misc/ConfigCacheIni.h"
#include "Misc/Paths.h"

#define LOCTEXT_NAMESPACE "WuSourceCodeAccessor"

namespace
{
	FString Quote(const FString& Value)
	{
		return FString::Printf(TEXT("\"%s\""), *Value);
	}

	FString ExecutableName(const TCHAR* Name)
	{
#if PLATFORM_WINDOWS
		return FString(Name) + TEXT(".exe");
#else
		return FString(Name);
#endif
	}

	/** Optional override in EditorPerProjectUserSettings.ini: [WuSourceCodeAccess] WuPath=... */
	FString ConfiguredPath(const TCHAR* Key)
	{
		FString Value;
		if (GConfig)
		{
			GConfig->GetString(TEXT("WuSourceCodeAccess"), Key, Value, GEditorPerProjectIni);
		}
		return Value;
	}
}

void FWuSourceCodeAccessor::Startup()
{
	RefreshAvailability();
}

void FWuSourceCodeAccessor::Shutdown()
{
}

void FWuSourceCodeAccessor::RefreshAvailability()
{
	WuCli = FindWuCli();
	WuUnreal = FindWuUnreal();
}

FString FWuSourceCodeAccessor::FindOnPath(const FString& Name)
{
	const FString PathVariable = FPlatformMisc::GetEnvironmentVariable(TEXT("PATH"));
#if PLATFORM_WINDOWS
	const TCHAR* Separator = TEXT(";");
#else
	const TCHAR* Separator = TEXT(":");
#endif
	TArray<FString> Directories;
	PathVariable.ParseIntoArray(Directories, Separator, true);
	for (const FString& Directory : Directories)
	{
		const FString Candidate = FPaths::Combine(Directory.TrimQuotes(), Name);
		if (FPaths::FileExists(Candidate))
		{
			return Candidate;
		}
	}
	return FString();
}

FString FWuSourceCodeAccessor::FindWuCli()
{
	TArray<FString> Candidates;
	Candidates.Add(ConfiguredPath(TEXT("WuPath")));
	Candidates.Add(FPlatformMisc::GetEnvironmentVariable(TEXT("WU_CLI")));
	Candidates.Add(FindOnPath(ExecutableName(TEXT("wu"))));
#if PLATFORM_WINDOWS
	const FString LocalAppData = FPlatformMisc::GetEnvironmentVariable(TEXT("LOCALAPPDATA"));
	const FString ProgramFiles = FPlatformMisc::GetEnvironmentVariable(TEXT("ProgramFiles"));
	Candidates.Add(FPaths::Combine(LocalAppData, TEXT("Programs/Wu/bin/wu.exe")));
	Candidates.Add(FPaths::Combine(ProgramFiles, TEXT("Wu/bin/wu.exe")));
#elif PLATFORM_MAC
	Candidates.Add(TEXT("/Applications/Wu.app/Contents/MacOS/cli"));
	Candidates.Add(TEXT("/usr/local/bin/wu"));
#else
	Candidates.Add(FPaths::Combine(FPlatformMisc::GetEnvironmentVariable(TEXT("HOME")), TEXT(".local/bin/wu")));
	Candidates.Add(TEXT("/usr/bin/wu"));
#endif
	for (const FString& Candidate : Candidates)
	{
		if (!Candidate.IsEmpty() && FPaths::FileExists(Candidate))
		{
			return Candidate;
		}
	}
	return FString();
}

FString FWuSourceCodeAccessor::FindWuUnreal()
{
	const FString Configured = ConfiguredPath(TEXT("WuUnrealPath"));
	if (!Configured.IsEmpty() && FPaths::FileExists(Configured))
	{
		return Configured;
	}
	const FString FromEnvironment = FPlatformMisc::GetEnvironmentVariable(TEXT("WU_UNREAL"));
	if (!FromEnvironment.IsEmpty() && FPaths::FileExists(FromEnvironment))
	{
		return FromEnvironment;
	}
	FString OnPath = FindOnPath(ExecutableName(TEXT("wu-unreal")));
	if (OnPath.IsEmpty())
	{
		// `cargo install` puts it here.
		const FString Home = FPlatformMisc::GetEnvironmentVariable(PLATFORM_WINDOWS ? TEXT("USERPROFILE") : TEXT("HOME"));
		const FString CargoBin = FPaths::Combine(Home, TEXT(".cargo/bin"), ExecutableName(TEXT("wu-unreal")));
		if (FPaths::FileExists(CargoBin))
		{
			OnPath = CargoBin;
		}
	}
	return OnPath;
}

FString FWuSourceCodeAccessor::ProjectDirectory()
{
	return FPaths::ConvertRelativePathToFull(FPaths::ProjectDir());
}

bool FWuSourceCodeAccessor::CanAccessSourceCode() const
{
	return !WuCli.IsEmpty();
}

FName FWuSourceCodeAccessor::GetFName() const
{
	return FName("Wu");
}

FText FWuSourceCodeAccessor::GetNameText() const
{
	return LOCTEXT("WuDisplayName", "Wu");
}

FText FWuSourceCodeAccessor::GetDescriptionText() const
{
	return LOCTEXT("WuDisplayDesc", "Open source code files in Wu");
}

bool FWuSourceCodeAccessor::Launch(const FString& Executable, const FString& Arguments, bool bHidden) const
{
	if (Executable.IsEmpty())
	{
		return false;
	}
	FProcHandle Handle = FPlatformProcess::CreateProc(
		*Executable, *Arguments,
		/*bLaunchDetached*/ true,
		/*bLaunchHidden*/ bHidden,
		/*bLaunchReallyHidden*/ bHidden,
		nullptr, 0, nullptr, nullptr);
	const bool bLaunched = Handle.IsValid();
	FPlatformProcess::CloseProc(Handle);
	return bLaunched;
}

bool FWuSourceCodeAccessor::OpenInWu(const TArray<FString>& Arguments) const
{
	// Always pass the project directory first so files open in the project's
	// window instead of a new one.
	FString CommandLine = Quote(ProjectDirectory());
	for (const FString& Argument : Arguments)
	{
		CommandLine += TEXT(" ") + Quote(Argument);
	}
	return Launch(WuCli, CommandLine, true);
}

bool FWuSourceCodeAccessor::OpenSolution()
{
	// Prefer wu-unreal: it refreshes the compile database and tasks before opening.
	if (!WuUnreal.IsEmpty() && FPaths::IsProjectFilePathSet())
	{
		const FString Project = FPaths::ConvertRelativePathToFull(FPaths::GetProjectFilePath());
		return Launch(WuUnreal, FString::Printf(TEXT("open %s"), *Quote(Project)), false);
	}
	return OpenInWu({});
}

bool FWuSourceCodeAccessor::OpenSolutionAtPath(const FString& InSolutionPath)
{
	FString Path = InSolutionPath;
	if (!FPaths::DirectoryExists(Path))
	{
		Path = FPaths::GetPath(Path);
	}
	if (Path.IsEmpty())
	{
		return OpenSolution();
	}
	return Launch(WuCli, Quote(FPaths::ConvertRelativePathToFull(Path)), true);
}

bool FWuSourceCodeAccessor::DoesSolutionExist() const
{
	// Wu opens the project folder directly; there is no solution file to generate.
	return true;
}

bool FWuSourceCodeAccessor::OpenFileAtLine(const FString& FullPath, int32 LineNumber, int32 ColumnNumber)
{
	const FString Path = FPaths::ConvertRelativePathToFull(FullPath);
	const int32 Line = FMath::Max(LineNumber, 1);
	const int32 Column = FMath::Max(ColumnNumber, 1);
	return OpenInWu({ FString::Printf(TEXT("%s:%d:%d"), *Path, Line, Column) });
}

bool FWuSourceCodeAccessor::OpenSourceFiles(const TArray<FString>& AbsoluteSourcePaths)
{
	TArray<FString> Paths;
	for (const FString& SourcePath : AbsoluteSourcePaths)
	{
		Paths.Add(FPaths::ConvertRelativePathToFull(SourcePath));
	}
	return OpenInWu(Paths);
}

bool FWuSourceCodeAccessor::AddSourceFiles(const TArray<FString>& AbsoluteSourcePaths, const TArray<FString>& AvailableModules)
{
	// Nothing to register: Wu sees new files through the file system, and clangd
	// infers flags for them from neighbours until the next `wu-unreal setup`.
	return true;
}

bool FWuSourceCodeAccessor::SaveAllOpenDocuments() const
{
	// Wu has no remote "save all" command yet.
	return false;
}

void FWuSourceCodeAccessor::Tick(const float DeltaTime)
{
}

#undef LOCTEXT_NAMESPACE
