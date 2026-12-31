#include "WuSourceCodeAccessor.h"

#include "Async/Async.h"
#include "HAL/FileManager.h"
#include "HAL/PlatformMisc.h"
#include "HAL/PlatformProcess.h"
#include "HAL/PlatformTime.h"
#include "Misc/ConfigCacheIni.h"
#include "Misc/OutputDevice.h"
#include "Misc/OutputDeviceRedirector.h"
#include "Misc/Paths.h"
#include "Misc/ScopeLock.h"

#define LOCTEXT_NAMESPACE "WuSourceCodeAccessor"

DEFINE_LOG_CATEGORY_STATIC(LogWuSourceCodeAccess, Log, All);

namespace
{
	/** Longest that a compile waits for Wu. */
	constexpr double SaveTimeoutSeconds = 10.0;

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

	/** Saves the files edited in the project's Wu window. Does nothing if Wu is not running. */
	bool SaveAllInWu(const FString& WuCli, const FString& ProjectDirectory)
	{
		if (WuCli.IsEmpty())
		{
			return false;
		}
		FProcHandle Handle = FPlatformProcess::CreateProc(
			*WuCli, *FString::Printf(TEXT("--save-all %s"), *Quote(ProjectDirectory)),
			/*bLaunchDetached*/ true,
			/*bLaunchHidden*/ true,
			/*bLaunchReallyHidden*/ true,
			nullptr, 0, nullptr, nullptr);
		if (!Handle.IsValid())
		{
			return false;
		}
		const double Deadline = FPlatformTime::Seconds() + SaveTimeoutSeconds;
		while (FPlatformProcess::IsProcRunning(Handle) && FPlatformTime::Seconds() < Deadline)
		{
			FPlatformProcess::Sleep(0.005f);
		}
		int32 ExitCode = INDEX_NONE;
		const bool bSaved = FPlatformProcess::GetProcReturnCode(Handle, &ExitCode) && ExitCode == 0;
		FPlatformProcess::CloseProc(Handle);
		return bSaved;
	}
}

/**
 * Live Coding neither calls SaveAllOpenDocuments nor has a delegate for the start of a
 * compile. It does log a line from the thread that tells the compiler to go ahead, for the
 * shortcut as well as the button. Log devices that take lines from any thread run inside
 * that call, so waiting here holds the compile back until the files are on disk.
 */
class FWuLiveCodingListener final : public FOutputDevice
{
public:
	FWuLiveCodingListener()
	{
		GLog->AddOutputDevice(this);
	}

	virtual ~FWuLiveCodingListener() override
	{
		if (GLog)
		{
			GLog->RemoveOutputDevice(this);
		}
	}

	void SetPaths(const FString& InWuCli, const FString& InProjectDirectory)
	{
		FScopeLock Lock(&PathsLock);
		WuCli = InWuCli;
		ProjectDirectory = InProjectDirectory;
	}

	virtual bool CanBeUsedOnAnyThread() const override { return true; }
	virtual bool CanBeUsedOnMultipleThreads() const override { return true; }

	virtual void Serialize(const TCHAR* Message, ELogVerbosity::Type Verbosity, const FName& Category) override
	{
		if (Category != LiveCodingCategory
			|| FCString::Strcmp(Message, TEXT("Starting Live Coding compile.")) != 0
			|| IsInGameThread())
		{
			return;
		}

		FString Cli;
		FString Directory;
		{
			FScopeLock Lock(&PathsLock);
			Cli = WuCli;
			Directory = ProjectDirectory;
		}
		if (Cli.IsEmpty())
		{
			return;
		}

		// This thread holds a lock on the log, so anything that may log runs on another
		// one, and a deadlock between them ends with the timeout.
		TSharedRef<TPromise<void>, ESPMode::ThreadSafe> Finished = MakeShared<TPromise<void>, ESPMode::ThreadSafe>();
		TFuture<void> Future = Finished->GetFuture();
		Async(EAsyncExecution::Thread, [Finished, Cli, Directory]()
		{
			const bool bSaved = SaveAllInWu(Cli, Directory);
			Finished->SetValue();
			if (!bSaved)
			{
				UE_LOG(LogWuSourceCodeAccess, Warning,
					TEXT("Wu did not save every file before this Live Coding compile. Look for files that also changed on disk."));
			}
		});
		Future.WaitFor(FTimespan::FromSeconds(SaveTimeoutSeconds));
	}

private:
	const FName LiveCodingCategory = TEXT("LogLiveCoding");
	FCriticalSection PathsLock;
	FString WuCli;
	FString ProjectDirectory;
};

FWuSourceCodeAccessor::FWuSourceCodeAccessor() = default;
FWuSourceCodeAccessor::~FWuSourceCodeAccessor() = default;

void FWuSourceCodeAccessor::Startup()
{
#if PLATFORM_WINDOWS
	LiveCodingListener = MakeUnique<FWuLiveCodingListener>();
#endif
	RefreshAvailability();
}

void FWuSourceCodeAccessor::Shutdown()
{
	LiveCodingListener.Reset();
}

void FWuSourceCodeAccessor::RefreshAvailability()
{
	WuCli = FindWuCli();
	WuUnreal = FindWuUnreal();
	if (LiveCodingListener)
	{
		LiveCodingListener->SetPaths(WuCli, ProjectDirectory());
	}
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
	return SaveAllInWu(WuCli, ProjectDirectory());
}

void FWuSourceCodeAccessor::Tick(const float DeltaTime)
{
}

#undef LOCTEXT_NAMESPACE
