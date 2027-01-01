#pragma once

#include "CoreMinimal.h"
#include "ISourceCodeAccessor.h"
#include "Templates/UniquePtr.h"

class FWuLiveCodingListener;

/**
 * Opens source files and the project in Wu. Select it under
 * Editor Preferences > General > Source Code > Source Code Editor.
 */
class FWuSourceCodeAccessor final : public ISourceCodeAccessor
{
public:
	FWuSourceCodeAccessor();
	virtual ~FWuSourceCodeAccessor() override;

	void Startup();
	void Shutdown();

	virtual void RefreshAvailability() override;
	virtual bool CanAccessSourceCode() const override;
	virtual FName GetFName() const override;
	virtual FText GetNameText() const override;
	virtual FText GetDescriptionText() const override;
	virtual bool OpenSolution() override;
	virtual bool OpenSolutionAtPath(const FString& InSolutionPath) override;
	virtual bool DoesSolutionExist() const override;
	virtual bool OpenFileAtLine(const FString& FullPath, int32 LineNumber, int32 ColumnNumber = 0) override;
	virtual bool OpenSourceFiles(const TArray<FString>& AbsoluteSourcePaths) override;
	virtual bool AddSourceFiles(const TArray<FString>& AbsoluteSourcePaths, const TArray<FString>& AvailableModules) override;
	virtual bool SaveAllOpenDocuments() const override;
	virtual void Tick(const float DeltaTime) override;

private:
	/** Path to Wu's command-line launcher (`bin/wu.exe` on Windows), empty if not found. */
	FString WuCli;
	/** Path to `wu-unreal`, empty if not found. Used to refresh the project model. */
	FString WuUnreal;
	/** Saves Wu's files at the start of each Live Coding compile. */
	TUniquePtr<FWuLiveCodingListener> LiveCodingListener;

	static FString FindWuCli();
	static FString FindWuUnreal();
	static FString FindOnPath(const FString& Name);
	static FString ProjectDirectory();

	bool Launch(const FString& Executable, const FString& Arguments, bool bHidden) const;
	bool OpenInWu(const TArray<FString>& Arguments) const;
};
